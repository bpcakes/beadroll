//! What the protocol asks of a store and its remote.
//!
//! An `Effects` method makes at most one durable write, so that the simulator can suspend or kill
//! a command between any two. `merge` makes several, and the simulator suspends within it too. In
//! production no effect suspends.

use std::collections::BTreeMap;

use beadroll_git::{Oid, TreeEntry};
use beadroll_store::{PublishedState, SegmentDigest, UncertainPush};

use super::super::merge::BoardMergeResult;
use super::super::pull::{ReconciledUncertain, SeededTip};
use super::super::remote::{BoardBuiltTree, BoardPushResult};
use crate::error::Error;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in super::super) enum TipSource {
    Seeded,
    Fetched,
}

pub(in super::super) struct RoundTip {
    pub(in super::super) source: TipSource,
    pub(in super::super) oid: Oid,
    pub(in super::super) listing: Vec<TreeEntry>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in super::super) enum SeedStanding {
    Consistent,
    Contradicted,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in super::super) enum LockBudget {
    Round,
    /// Bounded on its own and never cancelled, so an interrupted command still cleans up.
    Cleanup,
    /// As `Cleanup`, but not beyond the deadline of the command: the dirty mark, or a hint, does
    /// for an invalidation that has to be given up.
    Invalidation,
}

pub(in super::super) trait Effects {
    type WsLock;
    type State;

    fn observe(&mut self, state: Option<&Self::State>);
    fn after_unlock(&mut self);
    fn warn(&mut self, message: String);
    /// Whether a fetch that failed so shows that the publication on record is gone.
    fn contradicts_record(&mut self, error: &Error) -> bool;
    /// Tells with the error that a store could be forgotten by an obsolete record.
    fn still_on_record(&self, error: Error) -> Error;

    async fn marker(&mut self) -> Result<Option<UncertainPush>, Error>;
    async fn reuse(&mut self, seed: SeededTip) -> Result<Option<RoundTip>, Error>;
    async fn ready_fetch(&mut self) -> Result<(), Error>;
    async fn mark_dirty(&mut self) -> Result<(), Error>;
    async fn fetch(&mut self) -> Result<RoundTip, Error>;
    async fn reconcile(&mut self, tip: &Oid) -> Result<ReconciledUncertain, Error>;
    async fn push(&mut self, attempt: &UncertainPush) -> BoardPushResult;
    async fn keep_pushed(&mut self, attempt: &UncertainPush) -> Result<(), Error>;
    async fn pause(&mut self, attempt: u32) -> Result<(), Error>;
    async fn rebuild(&mut self) -> Result<(), Error>;

    async fn lock(&mut self, budget: LockBudget) -> Result<Self::WsLock, Error>;
    async fn seed_standing(
        &mut self,
        lock: &Self::WsLock,
        listing: &[TreeEntry],
    ) -> Result<SeedStanding, Error>;
    async fn prune(&mut self, lock: &Self::WsLock, listing: &[TreeEntry]) -> Result<(), Error>;
    async fn merge(
        &mut self,
        lock: &Self::WsLock,
        round: &RoundTip,
    ) -> Result<BoardMergeResult, Error>;
    async fn record(&mut self, lock: &Self::WsLock, published: PublishedState)
    -> Result<(), Error>;
    async fn record_nothing(&mut self, lock: &Self::WsLock) -> Result<(), Error>;
    async fn clear_dirty(&mut self, lock: &Self::WsLock);
    async fn build(&mut self, lock: &Self::WsLock, tip: &Oid) -> Result<BoardBuiltTree, Error>;
    async fn validate(&mut self, lock: &Self::WsLock) -> Result<Self::State, Error>;
    async fn commit(
        &mut self,
        lock: &Self::WsLock,
        tip: &Oid,
        tree: &Oid,
        digests: BTreeMap<String, SegmentDigest>,
        remote_lines: &BTreeMap<String, usize>,
    ) -> Result<(UncertainPush, i64), Error>;
    async fn write_marker(
        &mut self,
        lock: &Self::WsLock,
        push: &UncertainPush,
    ) -> Result<(), Error>;
    async fn clear_marker(&mut self, lock: &Self::WsLock) -> Result<(), Error>;
}
