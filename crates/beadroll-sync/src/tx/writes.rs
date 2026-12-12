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
    written(ws, actor, WriteResult::DiscardState, body).map(|(result, _)| result)
}

pub fn writing_state<T, E: From<Error>>(
    ws: &Workspace,
    actor: &Actor,
    body: impl FnOnce(&mut Tx<'_>) -> Result<T, E>,
) -> Result<(T, Option<State>), E> {
    written(ws, actor, WriteResult::KeepState, body)
        .map(|(result, spent)| (result, spent.materialized.into_state().ok()))
}

pub fn writing_spent<T, E: From<Error>>(
    ws: &Workspace,
    actor: &Actor,
    body: impl FnOnce(&mut Tx<'_>) -> Result<T, E>,
) -> Result<(T, Spent), E> {
    written(ws, actor, WriteResult::DiscardState, body)
}

fn written<T, E: From<Error>>(
    ws: &Workspace,
    actor: &Actor,
    keep: WriteResult,
    body: impl FnOnce(&mut Tx<'_>) -> Result<T, E>,
) -> Result<(T, Spent), E> {
    let (result, spent) = with_lock_keeping(ws, |_, deferred, out| -> Result<T, E> {
        let mut tx = Tx::new_deferred(ws, actor, deferred)?;
        let replica = tx.replica;
        if tx.state()?.chain_breaks().contains_key(replica.as_str()) {
            return Err(Error::JournalFork(OWN_CHAIN.to_owned()).into());
        }
        let result = body(&mut tx)?;
        if keep == WriteResult::KeepState {
            tx.state()?;
        }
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
        Ok(result)
    });
    Ok((result?, spent.map(Kept::into_value).unwrap_or_default()))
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
    use std::path::PathBuf;

    use beadroll_core::code::Code;
    use beadroll_core::json::{Object, Value};
    use beadroll_core::op::OpName;
    use beadroll_store::{
        Actor, append_events, pending_dir, pending_paths, private_dirs, segment_files,
        sweep_pending, write_attempt_file,
    };
    use beadroll_test_support::events::{Event, id, writer_id};
    use beadroll_test_support::{Machine, Sandbox, built_bead, json};

    use super::{SweptPending, writing, writing_state};
    use crate::Error;
    use crate::testing::{machine_workspace, store};
    use crate::tx::Tx;

    #[test]
    fn a_write_keeping_its_state_is_not_recorded_when_that_state_cannot_be_read() {
        let sandbox = Sandbox::new(built_bead());
        let machine = Machine::new(&sandbox, "a").with_bead(built_bead());
        machine.bead(["init", "--prefix", "ex"]);
        let key = machine.bead(["create", "x"]).expect("an issue")["id"]
            .as_str()
            .expect("an issue key")
            .to_owned();
        let other = "0000bb02";
        let waiting = Event::new(&id(2), "create")
            .replica(other)
            .deps(&[&id(1)])
            .data(json!({"key": "ex-waiting", "fields": {}}))
            .json();
        append_events(
            &machine_workspace(&sandbox, &machine, ""),
            writer_id(other),
            [waiting],
        )
        .unwrap();
        let ws = machine_workspace(&sandbox, &machine, "");
        let actor = Actor::writable(json!({"agent": "codex", "thread": "unreadable-state"}));
        assert!(!beadroll_store::projection(&ws).unwrap().extendable());
        let journal = || -> Vec<(PathBuf, Vec<u8>)> {
            let read = |path: PathBuf| {
                let data = std::fs::read(&path).unwrap();
                (path, data)
            };
            segment_files(&ws).unwrap().into_iter().map(read).collect()
        };
        let symlinked = ws.events_dir.join(other).join("000002.jsonl");
        let comment_then_symlink_a_segment = |tx: &mut Tx<'_>| -> Result<(), Error> {
            let uid = tx.state()?.resolve(&key).expect("the issue").uid();
            let mut data = Object::new();
            data.insert("text".into(), Value::from("unseen"));
            tx.emit(OpName::Comment, Some(&uid.to_string()), data, None)?;
            std::os::unix::fs::symlink("elsewhere", &symlinked).expect("a symlinked segment");
            Ok(())
        };
        let before = journal();

        let refused = writing_state(&ws, &actor, comment_then_symlink_a_segment)
            .expect_err("the state after the write cannot be read");
        assert_eq!(refused.code(), Code::Io);
        let said = refused.to_string();
        assert!(said.contains(&symlinked.display().to_string()), "{said}");
        std::fs::remove_file(&symlinked).unwrap();
        assert_eq!(journal(), before, "the refused write was recorded");
        assert!(!ws.wrote() && !ws.committed());

        writing(&ws, &actor, comment_then_symlink_a_segment).expect("a write keeping no state");
        std::fs::remove_file(&symlinked).unwrap();
        let bytes = |files: &[(PathBuf, Vec<u8>)]| -> usize {
            files.iter().map(|(_, data)| data.len()).sum()
        };
        assert!(
            bytes(&journal()) > bytes(&before),
            "the journal itself took the same write"
        );
        assert!(ws.wrote() && ws.committed());
    }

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
