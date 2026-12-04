//! The writes that go through a transaction: the store lock, a local write that appends what its
//! body emitted, and what each hands back of the transaction (nothing, its state, or what it held).

use std::path::PathBuf;

use beadroll_core::json::Value;
use beadroll_core::projection::Projection;
use beadroll_core::state::State;
use beadroll_store::{
    Actor, PublicationState, Sourced, Workspace, WorkspaceLock, attempt_path, pending_paths,
    remove, write_attempt_file,
};

use super::prepared::PreparedWrite;
use super::{Spent, Tx};
use crate::error::{Error, OWN_CHAIN};
use crate::link::Merged;
use crate::receipts::forget_receipts;

/// Large projections, merge results, and prepared writes set aside to be freed only after the
/// store lock is released ([`with_lock_deferred`]). Holding them here guarantees destruction
/// happens outside the lock on every exit path, including early errors.
#[derive(Default)]
pub(crate) struct Deferred {
    projections: Vec<Projection>,
    sourced: Vec<DeferredSourced>,
    merged: Vec<Merged>,
    spent: Vec<Spent>,
    prepared: Vec<PreparedWrite>,
}

struct DeferredSourced {
    _sourced: Sourced,
    // Last field: observes destruction after the sourced projection, in unit tests only.
    #[cfg(test)]
    _drop_probe: Option<super::DropProbe>,
}

impl Deferred {
    /// Holds a standalone `projection` until after the store lock releases.
    pub(crate) fn push_projection(&mut self, projection: Projection) {
        self.projections.push(projection);
    }
    /// Holds `sourced` until after the store lock releases.
    pub(crate) fn push_sourced(&mut self, ws: &Workspace, sourced: Sourced) {
        let _ = ws;
        self.sourced.push(DeferredSourced {
            _sourced: sourced,
            #[cfg(test)]
            _drop_probe: crate::link::merge_drop_probe(ws),
        });
    }

    /// Holds `merged` (and its projection) until after the store lock releases.
    pub(crate) fn push_merged(&mut self, merged: Merged) {
        self.merged.push(merged);
    }

    /// Holds a transaction's retained materialized view until after the store lock releases.
    pub(crate) fn push_spent(&mut self, spent: Spent) {
        self.spent.push(spent);
    }

    /// Holds `prepared` until after the store lock releases and returns a mutable handle to drain
    /// its sequential and ownership events while the lock is still held.
    pub(crate) fn push_prepared(&mut self, prepared: PreparedWrite) -> &mut PreparedWrite {
        let index = self.prepared.len();
        self.prepared.push(prepared);
        &mut self.prepared[index]
    }

    /// Extracts a deferred sourced projection for callers that retain it on an outer handle
    /// (`Link::merge`), disarming its deferred drop probe.
    pub(crate) fn take_sourced(&mut self) -> Option<Sourced> {
        self.sourced.pop().map(|entry| {
            #[cfg(test)]
            {
                let mut probe = entry._drop_probe;
                if let Some(probe) = &mut probe {
                    probe.disarm();
                }
            }
            entry._sourced
        })
    }
}

/// Whether the transaction must apply its emitted events for its caller.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WriteResult {
    /// The caller reads nothing after the write.
    DiscardState,
    /// The emitted events are applied, for a caller that reads the state after.
    KeepState,
}

/// Runs `body` holding the store lock, freeing everything placed in [`Deferred`] only after the
/// lock guard is dropped and unlocked, on both success and error paths.
pub(crate) fn with_lock_deferred<T, E: From<Error>>(
    ws: &Workspace,
    body: impl FnOnce(&WorkspaceLock<'_>, &mut Deferred) -> Result<T, E>,
) -> Result<T, E> {
    let mut deferred = Deferred::default();
    let result = {
        let lock = ws.lock().map_err(Error::from).map_err(E::from)?;
        body(&lock, &mut deferred)
    };
    drop(deferred);
    result
}

/// Runs `body` holding the store lock (`<ws>/lock`, `flock(2)` exclusive), the store's directories
/// made private first. `body` is given the lock, which a [`Link`](crate::Link) asks for where it
/// merges, publishes, rebuilds or maintains.
pub fn locked<T, E: From<Error>>(
    ws: &Workspace,
    body: impl FnOnce(&WorkspaceLock<'_>) -> Result<T, E>,
) -> Result<T, E> {
    let lock = ws.lock().map_err(Error::from).map_err(E::from)?;
    body(&lock)
}

/// The attempt counts: written, as one file, where every machine reads it.
pub(crate) fn confirm_ownership(ws: &Workspace, events: &[Value]) -> Result<(), Error> {
    if !events.is_empty() {
        write_attempt_file(ws, &attempt_path(ws, events), events)?;
        ws.record_commit();
    }
    Ok(())
}

/// A local write: `body` emits into a transaction, under the store lock; then the sequential
/// events are appended and ownership events made here (offline, or with no remote) count at once.
/// A command that went through retires its actor's receipts: a repeat of an earlier command is a
/// new command. Nothing is written if `body` fails. The transaction, which holds the store's whole
/// projection, is let go of once the lock is: freeing it is no part of the write, every command
/// waiting for the lock would wait for it too, and on a large tracker it takes about as long as
/// decoding the projection did (83 ms and 136 ms at 200,000 events; roll-lqjj.32, X10). A caller
/// whose process ends with its command does not have to free it at all ([`writing_spent`]).
pub fn writing<T, E: From<Error>>(
    ws: &Workspace,
    actor: &Actor,
    body: impl FnOnce(&mut Tx<'_>) -> Result<T, E>,
) -> Result<T, E> {
    written(ws, actor, WriteResult::DiscardState, body).map(|done| done.result)
}

/// [`writing`], and the state it leaves the store's journal in: the transaction's, with every
/// event it emitted, so that a command that answers from it does not read the store again
/// (roll-lqjj.29). `None` when the transaction cannot have it; the store's is then read as before.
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

/// [`writing`], and what its transaction held, handed over instead of let go of: for a caller
/// whose process ends with its command, which then keeps it until the process exits rather than
/// freeing it (roll-lqjj.42). The caller lets go of it first when it goes on to read a state or to
/// publish, so that it does not hold two: that is the caller's to see to, nothing here does.
pub fn writing_spent<T, E: From<Error>>(
    ws: &Workspace,
    actor: &Actor,
    body: impl FnOnce(&mut Tx<'_>) -> Result<T, E>,
) -> Result<(T, Spent), E> {
    written(ws, actor, WriteResult::DiscardState, body).map(|done| (done.result, done.spent))
}

/// A write that went through: what its body returned, whether its retained view has every event
/// applied (when [`written`] was asked to), and that view, kept beyond the lock's lifetime.
struct Written<T> {
    result: T,
    applied: bool,
    spent: Spent,
}

/// [`writing`], with the transaction's state at the end when `keep` asks for it. Preparing consumes
/// the transaction. Its view and any unwritten events survive the lock on failure too
/// (roll-lqjj.32); successful writes return the view for extraction or retention.
fn written<T, E: From<Error>>(
    ws: &Workspace,
    actor: &Actor,
    keep: WriteResult,
    body: impl FnOnce(&mut Tx<'_>) -> Result<T, E>,
) -> Result<Written<T>, E> {
    let mut spent = Spent::default();
    let result = with_lock_deferred(ws, |_, deferred| -> Result<(T, bool), E> {
        let mut tx = Tx::new_deferred(ws, actor, deferred)?;
        let built = (|| {
            let replica = tx.replica.clone();
            if tx.state()?.chain_breaks().contains_key(&replica) {
                return Err(Error::JournalFork(OWN_CHAIN.to_owned()).into());
            }
            body(&mut tx)
        })();
        // the events emitted applied while the transaction still has them
        let applied = built.is_ok() && keep == WriteResult::KeepState && tx.state().is_ok();
        let (prepared, retained) = tx.prepare();
        spent = retained;
        let prepared = deferred.push_prepared(prepared);
        // Even a failed body releases its large view only after the lock is gone.
        let result = built?;
        let mut finish = || -> Result<(), Error> {
            let sequenced = prepared.append(ws)?;
            if !prepared.ownership.is_empty() {
                confirm_ownership(ws, &prepared.ownership)?;
            }
            if sequenced || !prepared.ownership.is_empty() {
                forget_receipts(ws, &actor.value)?;
                ws.set_wrote(PublicationState::Unpublished);
            }
            Ok(())
        };
        finish()?;
        Ok((result, applied))
    });
    let (result, applied) = result?;
    Ok(Written {
        result,
        applied,
        spent,
    })
}

/// Swept pending attempts reduced to their fence need and `(attempt, receipt)` paths, freeing the
/// decoded event payloads before tree construction or network pushes.
pub(crate) struct SweptPending {
    pub(crate) any: bool,
    paths: Vec<(PathBuf, PathBuf)>,
}

impl SweptPending {
    /// Consumes swept pending attempts, keeping only whether any were present and their removable
    /// `(attempt, receipt)` paths.
    pub(crate) fn from_swept(ws: &Workspace, attempts: Vec<Vec<Value>>) -> Self {
        let any = !attempts.is_empty();
        let paths = attempts
            .iter()
            .filter_map(|events| pending_paths(ws, events))
            .collect();
        Self { any, paths }
    }

    /// Removes each swept attempt's pending file and receipt.
    pub(crate) fn drop_files(&self) -> Result<(), Error> {
        for (attempt, receipt) in &self.paths {
            remove(attempt)?;
            remove(receipt)?;
        }
        Ok(())
    }
}

/// Removes these attempts' pending files and their receipts.
pub fn drop_pending(ws: &Workspace, attempts: &[Vec<Value>]) -> Result<(), Error> {
    for events in attempts {
        // an attempt with no id was never written as a pending file
        if let Some((attempt, receipt)) = pending_paths(ws, events) {
            remove(&attempt)?;
            remove(&receipt)?;
        }
    }
    Ok(())
}
