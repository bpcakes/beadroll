pub(crate) mod ack;
mod exchange;
pub(crate) mod init;
mod join;
pub(crate) mod local;
pub(crate) mod merge;
mod on_store;
mod protocol;
pub(crate) mod pull;
mod rebind;
pub(crate) mod remote;
pub(crate) mod transport;

pub(crate) use exchange::exchange_board_observed;
pub use exchange::{BoardExchangeFailure, BoardExchangeOutcome, exchange_board};
pub use init::{BoardInitOutcome, BoardInitRequest, init_board};
pub use join::{BoardJoinOutcome, BoardJoinRequest, join_board};
pub use pull::{
    BoardPublication, BoardPullOutcome, SeededTip, ThrottledBoardPull, UncertainResolution,
    pull_board, pull_board_if_last_sync_stale, pull_board_if_stale, pull_board_with_lock_wait,
};
pub use rebind::{BoardRebindOutcome, BoardRebindRequest, SshCommandUpdate, rebind_board};

use beadroll_store::BoardWsLock;

use crate::error::Error;
use crate::link::{MergeProgress, SyncDirection};

pub trait BoardValidator {
    type State;

    fn validate_after_merge(
        &mut self,
        ws_lock: &BoardWsLock<'_>,
        direction: SyncDirection,
        progress: MergeProgress,
    ) -> Result<Self::State, Error>;

    fn after_unlock(&mut self) {}
}

#[derive(Clone, Copy, Debug, Default)]
pub struct NoopBoardValidator;

impl BoardValidator for NoopBoardValidator {
    type State = ();

    fn validate_after_merge(
        &mut self,
        _ws_lock: &BoardWsLock<'_>,
        _direction: SyncDirection,
        _progress: MergeProgress,
    ) -> Result<(), Error> {
        Ok(())
    }
}

#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_boundary;
#[cfg(test)]
mod tests_damage;
#[cfg(test)]
mod tests_dirty;
#[cfg(test)]
mod tests_edge;
#[cfg(test)]
mod tests_formats;
#[cfg(test)]
mod tests_hardening;
#[cfg(test)]
mod tests_invalidation;
#[cfg(test)]
mod tests_oversized;
#[cfg(test)]
mod tests_permissions;
#[cfg(test)]
mod tests_races;
#[cfg(test)]
mod tests_recovery;
#[cfg(test)]
mod tests_remote;
#[cfg(test)]
mod tests_schedules;
#[cfg(test)]
pub(crate) mod tests_support;
