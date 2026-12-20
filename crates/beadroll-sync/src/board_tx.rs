mod batch;
mod inbox;
mod rekey;
mod write;

#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_checkpoint;
#[cfg(test)]
mod tests_drops;
#[cfg(test)]
mod tests_races;
#[cfg(test)]
mod tests_rekey;
#[cfg(test)]
mod tests_rekey_foreign;
#[cfg(test)]
mod tests_rekey_hardening;

#[cfg(test)]
pub(crate) use tests_drops::{board_drop_probe, board_journal_drop_probe};

pub use batch::{
    EncodedBoardBatch, ReplyAwaitMode, build_board_event_batch, plan_ask_await_delta,
    plan_reply_await_delta, plan_thread_status,
};
pub use inbox::commit_board_inbox;
pub use rekey::{BoardRekeyCompletion, BoardRekeyOutcome, rekey_board};
pub use write::{
    BoardEmitOutcome, BoardTxPlan, BoardWriteMode, BoardWriteOutcome, BoardWriteTarget,
    BoardWriteWarning, BoardWriteWarningKind, emit_board_event, mutate_board, try_mutate_board,
};

use beadroll_core::board::{BoardCauses, BoardProjection};
use beadroll_core::id::ReplicaId;
use beadroll_git::{Cancel, Deadline};
use beadroll_store::{BoardStore, BoardWsLock};

use crate::board_sync::BoardValidator;
use crate::error::Error;
use crate::link::{MergeProgress, SyncDirection};
use crate::tx::{BoardValidated, Deferred, with_board_lock_deferred};

pub(crate) const OWN_BOARD_CHAIN_BREAK: &str = "this machine's board journal no longer forms one \
    chain: run `bead board rekey` to mint a fresh store replica identity.";

/// Update local state against the current board. The callback holds ws.lock,
/// so network I/O and output belong outside it. Replay data drops after unlock.
pub fn with_locked_board_projection<T, E: From<Error>>(
    store: &BoardStore,
    deadline: Deadline,
    cancel: Option<&Cancel>,
    update: impl FnOnce(&BoardWsLock<'_>, &BoardProjection) -> Result<T, E>,
) -> Result<T, E> {
    with_board_lock_deferred(store, deadline, cancel, |lock, deferred| {
        let guard = deferred.board_projection_locked(lock)?;
        let projection = guard.as_ref().ok_or_else(|| {
            Error::Validation("missing board projection under ws.lock".to_owned())
        })?;
        update(lock, projection)
    })
}

#[derive(Debug, Default)]
pub struct BoardStateValidator {
    deferred: Deferred,
    sync_alias: Option<String>,
}

impl BoardStateValidator {
    pub fn new() -> Self {
        Self::default()
    }

    fn for_alias(alias: Option<&str>) -> Self {
        Self {
            sync_alias: alias.map(str::to_owned),
            ..Self::default()
        }
    }
}

impl BoardValidator for BoardStateValidator {
    type State = BoardValidated;

    fn validate_after_merge(
        &mut self,
        ws_lock: &BoardWsLock<'_>,
        direction: SyncDirection,
        _progress: MergeProgress,
    ) -> Result<BoardValidated, Error> {
        let guard = self.deferred.board_projection_locked(ws_lock)?;
        if direction == SyncDirection::Exchange {
            let Some(projection) = guard.as_ref() else {
                return Err(Error::Validation(
                    "missing board projection during validation".to_owned(),
                ));
            };
            checked_board_causes_for(
                projection,
                ws_lock.binding().replica,
                self.sync_alias.as_deref(),
            )?;
        }
        guard.into_board_validated()
    }

    fn after_unlock(&mut self) {
        self.deferred.clear();
    }
}

fn checked_board_causes(
    projection: &BoardProjection,
    replica: ReplicaId,
) -> Result<BoardCauses, Error> {
    checked_board_causes_for(projection, replica, None)
}

fn checked_board_causes_for(
    projection: &BoardProjection,
    replica: ReplicaId,
    alias: Option<&str>,
) -> Result<BoardCauses, Error> {
    let causes = projection.causes_for(replica);
    if causes.has_chain_break {
        return Err(Error::JournalFork(OWN_BOARD_CHAIN_BREAK.to_owned()));
    }
    if !causes.predecessor_placed {
        return Err(Error::JournalFork(format!(
            "this machine's last board event is waiting on a missing dependency: \
             run `{}` or `bead board rekey` to recover.",
            crate::link::board_sync_command(alias)
        )));
    }
    Ok(causes)
}
