use std::path::PathBuf;

use beadroll_core::json::Value;
use beadroll_core::state::State;
use beadroll_store::{
    Actor, PublicationState, Workspace, attempt_path, drop_unlanded, pending_paths,
    write_attempt_file,
};

use super::deferred::{Kept, with_lock_keeping};
use super::{Spent, Tx};
use crate::error::{Error, OWN_CHAIN};
use crate::receipts::forget_receipts;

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
        write_attempt_file(ws, &attempt_path(ws, events), events)?;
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
        let sequenced = prepared.append(ws)?;
        if !prepared.ownership.is_empty() {
            confirm_ownership(ws, &prepared.ownership)?;
        }
        if sequenced || !prepared.ownership.is_empty() {
            forget_receipts(ws, &actor.value)?;
            ws.set_wrote(PublicationState::Unpublished);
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
    use std::collections::BTreeMap;
    use std::ffi::OsString;
    use std::sync::Arc;

    use beadroll_core::code::Code;
    use beadroll_core::json::Object;
    use beadroll_store::{
        Settings, Workspace, pending_dir, pending_paths, private_dirs, sweep_pending,
        write_attempt_file,
    };
    use beadroll_test_support::events::{Event, id};
    use beadroll_test_support::{Sandbox, built_bead};

    use super::SweptPending;

    #[test]
    fn a_fenced_attempt_whose_receipt_cannot_be_removed_is_left_for_the_next_sweep() {
        let sandbox = Sandbox::new(built_bead());
        let home = sandbox.root().join("home");
        let vars = BTreeMap::from([(OsString::from("BEAD_HOME"), home.into_os_string())]);
        let root = sandbox.root();
        let settings =
            Settings::from_process(vars, None, root.as_os_str().into(), root.into(), &|_| None)
                .unwrap();
        let ws = Workspace::new(Arc::new(settings), "fenced", None, None, Object::new()).unwrap();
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
