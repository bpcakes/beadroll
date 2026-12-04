//! Sync and ownership protocols: local transactions, remote
//! fetch/merge/publish, maintenance, pending-attempt settlement, unpublished counts, receipts and
//! fences.
//!
//! Commands try up to [`ROUNDS`] rounds, waiting outside the store lock for a random duration up
//! to `0.1 × 2^(attempt − 1)` seconds (capped at two seconds) between contested rounds, with one
//! `sync.git` damage-rebuild allowance per command. Materialized projections and attempt payloads
//! ([`Spent`]) are dropped outside the store lock, and receipt classification preserves idempotent
//! retries across lost acknowledgements.

mod error;
mod link;
mod ownership;
mod receipts;
mod synchronise;
mod tx;

pub use beadroll_git::PushOutcome;
pub use error::Error;
pub use link::{FetchedHead, FetchedTip, Link, MergedTip, PublishMode, PublishOutcome};
pub use ownership::{
    Coordinated, Mode, Settled, coordinated, coordinated_until_answered, settle_pending,
};
pub use receipts::Accepted;
pub use synchronise::{
    NetworkMode, ROUNDS, Synced, adopt_published, destination, pause, publish_soon,
    publish_soon_at, publish_soon_to, refused, synchronise, unpublished_count,
};
pub use tx::{
    Attempt, Emitter, Minted, Spent, Tx, drop_pending, locked, writing, writing_spent,
    writing_state,
};
