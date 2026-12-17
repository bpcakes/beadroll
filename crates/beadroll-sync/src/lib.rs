pub mod board_sync;
mod counts;
mod error;
mod link;
mod ownership;
mod receipts;
mod synchronise;
#[cfg(test)]
mod testing;
mod tx;

pub use beadroll_git::PushOutcome;
pub use board_sync::{
    BoardExchangeFailure, BoardExchangeOutcome, BoardInitOutcome, BoardInitRequest,
    BoardJoinOutcome, BoardJoinRequest, BoardPublication, BoardPullOutcome, BoardRebindOutcome,
    BoardRebindRequest, BoardValidator, NoopBoardValidator, SeededTip, SshCommandUpdate,
    UncertainResolution, exchange_board, init_board, join_board, pull_board, rebind_board,
};
pub use counts::{unpublished_count, unpublished_count_from, unpublished_count_strict};
pub use error::Error;
pub use link::{JournalFormat, Link, MergeProgress, PublishMode, SyncDirection};
pub use ownership::{
    Coordinated, Mode, coordinated_for_answer, coordinated_for_answer_with_state,
    coordinated_until_answered, coordinated_until_answered_with_state,
};
pub use receipts::{Accepted, AttemptEvent};
pub use synchronise::{
    ExchangeOutcome, NetworkMode, ROUNDS, SyncAttempt, SyncFailureKind, SyncSideEffects, Synced,
    destination, publish_exchange_at, publish_exchange_to, publish_soon, publish_soon_at,
    publish_soon_to, synchronise, synchronise_into,
};
pub use tx::{
    Attempt, Emitter, Minted, OwnershipAttempt, Spent, Tx, locked, writing, writing_spent,
    writing_state,
};
