use std::path::PathBuf;

use beadroll_core::json::Value;
use beadroll_core::state::State;
use beadroll_store::{
    Actor, PublicationState, Workspace, drop_unlanded, pending_paths, validated_attempt_path,
};

use super::deferred::{Kept, with_lock_keeping};
use super::{Spent, Tx};
use crate::error::{Error, OWN_CHAIN};
use crate::receipts::{matching_actor_receipts, retire_actor_receipts};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WriteResult {
    DiscardState,
    KeepState,
}

pub fn locked<T, E: From<Error>>(
    ws: &Workspace,
    body: impl FnOnce() -> Result<T, E>,
) -> Result<T, E> {
    let _lock = ws.lock().map_err(Error::from).map_err(E::from)?;
    body()
}

pub(crate) fn confirm_ownership(ws: &Workspace, events: &[Value]) -> Result<(), Error> {
    if !events.is_empty() {
        validated_attempt_path(ws, events)?
            .check(ws)?
            .write(ws, events)?;
        ws.record_commit();
    }
    Ok(())
}

pub fn writing<T, E: From<Error>>(
    ws: &Workspace,
    actor: &Actor,
    body: impl FnOnce(&mut Tx<'_>) -> Result<T, E>,
) -> Result<T, E> {
    written(ws, actor, WriteResult::DiscardState, body).map(|done| done.result)
}

pub fn writing_state<T, E: From<Error>>(
    ws: &Workspace,
    actor: &Actor,
    body: impl FnOnce(&mut Tx<'_>) -> Result<T, E>,
) -> Result<(T, Option<State>), E> {
    written(ws, actor, WriteResult::KeepState, body).map(|done| {
        let state = done
            .applied
            .then(|| done.spent.materialized.into_state().ok())
            .flatten();
        (done.result, state)
    })
}

pub fn writing_spent<T, E: From<Error>>(
    ws: &Workspace,
    actor: &Actor,
    body: impl FnOnce(&mut Tx<'_>) -> Result<T, E>,
) -> Result<(T, Spent), E> {
    written(ws, actor, WriteResult::DiscardState, body).map(|done| (done.result, done.spent))
}

struct Written<T> {
    result: T,
    applied: bool,
    spent: Spent,
}

fn written<T, E: From<Error>>(
    ws: &Workspace,
    actor: &Actor,
    keep: WriteResult,
    body: impl FnOnce(&mut Tx<'_>) -> Result<T, E>,
) -> Result<Written<T>, E> {
    let (result, spent) = with_lock_keeping(ws, |_, deferred, out| -> Result<(T, bool), E> {
        let mut tx = Tx::new_deferred(ws, actor, deferred)?;
        let replica = tx.replica.clone();
        if tx.state()?.chain_breaks().contains_key(&replica) {
            return Err(Error::JournalFork(OWN_CHAIN.to_owned()).into());
        }
        let result = body(&mut tx)?;
        let applied = keep == WriteResult::KeepState && tx.state().is_ok();
        let (mut prepared, retained) = tx.prepare(deferred);
        let receipts = if prepared.has_writes() {
            matching_actor_receipts(ws, &actor.value)?
        } else {
            Vec::new()
        };
        let ownership = if !prepared.ownership.is_empty() {
            Some(
                validated_attempt_path(ws, &prepared.ownership)
                    .and_then(|target| target.check(ws))
                    .map_err(Error::from)?,
            )
        } else {
            None
        };
        let sequenced = prepared.append(ws)?;
        if let Some(target) = ownership {
            target.write(ws, &prepared.ownership).map_err(Error::from)?;
            ws.record_commit();
        }
        if sequenced || !prepared.ownership.is_empty() {
            ws.set_wrote(PublicationState::Unpublished);
            retire_actor_receipts(&receipts)?;
        }
        out.keep(retained);
        Ok((result, applied))
    });
    let (result, applied) = result?;
    Ok(Written {
        result,
        applied,
        spent: spent.map(Kept::into_value).unwrap_or_default(),
    })
}

pub(crate) struct SweptPending {
    pub(crate) any: bool,
    paths: Vec<PathBuf>,
}

impl SweptPending {
    pub(crate) fn from_swept(ws: &Workspace, attempts: Vec<Vec<Value>>) -> Self {
        let any = !attempts.is_empty();
        let paths = attempts
            .iter()
            .filter_map(|events| pending_paths(ws, events).map(|(pending, _)| pending))
            .collect();
        Self { any, paths }
    }

    pub(crate) fn drop_files(&self) -> Result<(), Error> {
        for pending in &self.paths {
            drop_unlanded(pending)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use beadroll_core::code::Code;
    use beadroll_store::{
        pending_dir, pending_paths, private_dirs, sweep_pending, write_attempt_file,
    };
    use beadroll_test_support::events::{Event, id};
    use beadroll_test_support::{Sandbox, built_bead};

    use super::SweptPending;
    use crate::testing::store;

    #[test]
    fn a_fenced_attempt_whose_receipt_cannot_be_removed_is_left_for_the_next_sweep() {
        let sandbox = Sandbox::new(built_bead());
        let ws = store(&sandbox, "fenced");
        let events = [Event::new(&id(1), "claim").json()];
        let (pending, receipt) = pending_paths(&ws, &events).unwrap();
        private_dirs(&pending_dir(&ws), &ws.settings.failpoints).unwrap();
        write_attempt_file(&ws, &pending, &events).unwrap();
        std::fs::create_dir(&receipt).unwrap();
        let lock = ws.lock().unwrap();
        let swept = SweptPending::from_swept(&ws, sweep_pending(&lock).unwrap());
        assert!(swept.any);

        assert_eq!(swept.drop_files().unwrap_err().code(), Code::Io);
        assert_eq!(sweep_pending(&lock).unwrap(), [events]);

        std::fs::remove_dir(&receipt).unwrap();
        swept.drop_files().unwrap();
        assert!(sweep_pending(&lock).unwrap().is_empty());
        assert!(!pending.exists() && !receipt.exists());
    }
}
