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
pub use counts::{unpublished_count, unpublished_count_from, unpublished_count_strict};
pub use error::Error;
pub use link::{Link, PublishMode};
pub use ownership::{
    Coordinated, Mode, coordinated_for_answer, coordinated_for_answer_with_state,
    coordinated_until_answered, coordinated_until_answered_with_state, preview_ownership,
};
pub use receipts::{Accepted, AttemptDep, AttemptEvent};
pub use synchronise::{
    ExchangeOutcome, NetworkMode, ROUNDS, SyncAttempt, SyncFailureKind, SyncSideEffects, Synced,
    destination, publish_exchange_at, publish_exchange_to, publish_soon, publish_soon_at,
    publish_soon_to, synchronise, synchronise_into,
};
pub use tx::{
    Attempt, Emitter, Minted, OwnershipAttempt, Spent, Tx, locked, writing, writing_spent,
    writing_state,
};
