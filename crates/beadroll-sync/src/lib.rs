mod board_sync;
mod board_tx;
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
    ThrottledBoardPull, UncertainResolution, exchange_board, init_board, join_board, pull_board,
    pull_board_if_last_sync_stale, pull_board_if_stale, pull_board_with_lock_wait, rebind_board,
};
pub use board_tx::{
    BoardEmitOutcome, BoardRekeyCompletion, BoardRekeyOutcome, BoardStateValidator, BoardTxPlan,
    BoardWriteMode, BoardWriteOutcome, BoardWriteTarget, BoardWriteWarning, BoardWriteWarningKind,
    EncodedBoardBatch, ReplyAwaitMode, build_board_event_batch, commit_board_inbox,
    emit_board_event, mutate_board, plan_ask_await_delta, plan_reply_await_delta,
    plan_thread_status, rekey_board, try_mutate_board, with_locked_board_projection,
};
pub use counts::{unpublished_count, unpublished_count_from, unpublished_count_strict};
pub use error::Error;
pub use link::{JournalFormat, Link, MergeProgress, PublishMode, SyncDirection};
pub use ownership::{
    Coordinated, Mode, coordinated_for_answer, coordinated_for_answer_with_state,
    coordinated_until_answered, coordinated_until_answered_with_state, preview_ownership,
};
pub use receipts::{Accepted, AttemptDep, AttemptEvent};
pub use synchronise::{
    ExchangeOutcome, NetworkMode, Outclaimed, ROUNDS, SyncAttempt, SyncFailureKind,
    SyncSideEffects, Synced, destination, publish_exchange_at, publish_exchange_to, publish_soon,
    publish_soon_at, publish_soon_to, synchronise, synchronise_into,
};
pub use tx::{
    Attempt, BoardValidated, Emitter, Minted, OwnershipAttempt, Spent, Tx, locked, writing,
    writing_spent, writing_state,
};
