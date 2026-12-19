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
    BoardEmitOutcome, BoardTxPlan, BoardWriteMode, BoardWriteOutcome, BoardWriteWarning,
    emit_board_event, mutate_board, try_mutate_board,
};

use beadroll_core::board::{BoardCauses, BoardProjection};
use beadroll_core::id::ReplicaId;
use beadroll_store::BoardWsLock;

use crate::board_sync::BoardValidator;
use crate::error::Error;
use crate::link::{MergeProgress, SyncDirection};
use crate::tx::{BoardValidated, Deferred};

pub(crate) const OWN_BOARD_CHAIN_BREAK: &str = "this machine's board journal no longer forms one \
    chain: run `bead board rekey` to mint a fresh store replica identity.";

pub(crate) const OWN_BOARD_PREDECESSOR_UNPLACED: &str = "this machine's last board event is \
    waiting on a missing dependency: run `bead board sync` or `bead board rekey` to recover.";

#[derive(Debug, Default)]
pub struct BoardStateValidator {
    deferred: Deferred,
}

impl BoardStateValidator {
    pub fn new() -> Self {
        Self::default()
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
            checked_board_causes(projection, ws_lock.binding().replica)?;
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
    let causes = projection.causes_for(replica);
    if causes.has_chain_break {
        return Err(Error::JournalFork(OWN_BOARD_CHAIN_BREAK.to_owned()));
    }
    if !causes.predecessor_placed {
        return Err(Error::JournalFork(
            OWN_BOARD_PREDECESSOR_UNPLACED.to_owned(),
        ));
    }
    Ok(causes)
}
