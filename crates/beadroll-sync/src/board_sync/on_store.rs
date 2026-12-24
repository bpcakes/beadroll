use std::collections::BTreeMap;
use std::pin::pin;
use std::sync::Arc;
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use beadroll_git::{Cancel, Deadline, Oid, TreeEntry};
use beadroll_store::{
    BoardBinding, BoardMeta, BoardStore, BoardTransportLock, BoardWsLock, PublishedState,
    SegmentDigest, UncertainPush,
};

use super::BoardValidator;
use super::ack::{
    CLEANUP_LOCK_TIMEOUT, ExchangeAccum, build_published_state, prune_contradicted_published_state,
    seed_standing, shows_the_board_gone,
};
use super::merge::{
    BoardMergeResult, BoardMergeScope, count_newly_pushed_lines, merge_board_segments,
};
use super::protocol::{Effects, LockBudget, RoundTip, SeedStanding, TipSource};
use super::pull::{
    ReconciledUncertain, SeededTip, fetch_and_list, reconcile_uncertain_push,
    verify_binding_unchanged,
};
use super::remote::{BoardBuiltTree, BoardPushResult, BoardRemote};
use crate::error::Error;
use crate::link::SyncDirection;
use crate::synchronise::pause;

/// How long a command waits for the locks of its store.
#[derive(Clone, Copy, Debug)]
pub(super) enum LockWait {
    Until(Deadline),
    PerLock(Duration),
}

impl LockWait {
    pub(super) fn limits(self, store: &BoardStore) -> (Deadline, Option<&Cancel>) {
        let env = &store.workspace().settings.git;
        let deadline = match self {
            Self::Until(deadline) => deadline,
            Self::PerLock(wait) => Deadline::after(wait),
        };
        (
            deadline.min(env.deadline()),
            env.cancellation().map(Arc::as_ref),
        )
    }

    pub(super) fn lock_transport(
        self,
        store: &BoardStore,
    ) -> Result<BoardTransportLock<'_>, Error> {
        let (deadline, cancel) = self.limits(store);
        Ok(store.lock_transport(deadline, cancel)?)
    }
}

/// No effect on a store suspends, so the first poll completes a command.
pub(super) fn completed<T>(command: impl Future<Output = T>) -> Option<T> {
    match pin!(command).poll(&mut Context::from_waker(Waker::noop())) {
        Poll::Ready(ended) => Some(ended),
        Poll::Pending => None,
    }
}

pub(super) fn suspended() -> Error {
    Error::Validation("a board command was suspended".to_owned())
}

/// What a command does to its store and the remote, under the store's transport.lock.
pub(super) struct OnStore<'a, V, O> {
    pub(super) store: &'a BoardStore,
    transport: &'a BoardTransportLock<'a>,
    pub(super) binding: BoardBinding,
    pub(super) remote: &'a mut (dyn BoardRemote + 'a),
    validator: &'a mut V,
    observe: O,
    pub(super) acc: ExchangeAccum,
    waits: LockWait,
    direction: SyncDirection,
}

impl<'a, V, O> OnStore<'a, V, O>
where
    V: BoardValidator,
    O: FnMut(&BoardBinding, Option<&V::State>),
{
    pub(super) fn new(
        transport: &'a BoardTransportLock<'a>,
        remote: &'a mut (dyn BoardRemote + 'a),
        validator: &'a mut V,
        observe: O,
        waits: LockWait,
        direction: SyncDirection,
    ) -> Self {
        let binding = transport.binding().clone();
        Self {
            store: transport.store(),
            transport,
            remote,
            validator,
            observe,
            acc: ExchangeAccum {
                binding: Some(binding.clone()),
                ..ExchangeAccum::default()
            },
            binding,
            waits,
            direction,
        }
    }
}

impl<'a, V, O> Effects for OnStore<'a, V, O>
where
    V: BoardValidator,
    O: FnMut(&BoardBinding, Option<&V::State>),
{
    type WsLock = BoardWsLock<'a>;
    type State = V::State;

    fn observe(&mut self, state: Option<&V::State>) {
        (self.observe)(&self.binding, state);
    }

    fn after_unlock(&mut self) {
        self.validator.after_unlock();
    }

    fn warn(&mut self, message: String) {
        self.acc.warnings.push(message);
    }

    fn contradicts_record(&mut self, error: &Error) -> bool {
        self.remote.found_another_board() || shows_the_board_gone(error)
    }

    fn still_on_record(&self, error: Error) -> Error {
        Error::WithHint {
            source: Box::new(error),
            hint: format!(
                "local publication state could not be invalidated; run `{}` \
                   successfully before `bead board leave --forget` (forced deletion may lose \
                   unpublished data)",
                self.store.sync_command()
            ),
        }
    }

    async fn marker(&mut self) -> Result<Option<UncertainPush>, Error> {
        Ok(UncertainPush::read(self.store.dir())?)
    }

    async fn reuse(&mut self, seed: SeededTip) -> Result<Option<RoundTip>, Error> {
        let listing = self.remote.reuse(seed.tip())?;
        Ok(listing.map(|listing| RoundTip {
            source: TipSource::Seeded,
            oid: seed.tip().clone(),
            listing,
        }))
    }

    async fn ready_fetch(&mut self) -> Result<(), Error> {
        self.remote.ready()
    }

    async fn mark_dirty(&mut self) -> Result<(), Error> {
        let marked = match self.transport.is_publication_dirty() {
            Ok(true) => self.transport.flush_publication_dirty_dir(),
            Ok(false) => self.transport.mark_publication_dirty(),
            Err(err) => Err(err),
        };
        Ok(marked?)
    }

    async fn fetch(&mut self) -> Result<RoundTip, Error> {
        let (oid, listing) = fetch_and_list(self.remote, &self.binding)?;
        Ok(RoundTip {
            source: TipSource::Fetched,
            oid,
            listing,
        })
    }

    async fn reconcile(&mut self, tip: &Oid) -> Result<ReconciledUncertain, Error> {
        reconcile_uncertain_push(self.remote, &self.binding, tip, self.store.dir())
    }

    async fn push(&mut self, attempt: &UncertainPush) -> BoardPushResult {
        self.remote
            .publish(&attempt.commit_oid, attempt.fetched_tip.as_ref())
    }

    async fn keep_pushed(&mut self, attempt: &UncertainPush) -> Result<(), Error> {
        if self.store.workspace().settings.git.check().is_err() {
            return Ok(());
        }
        self.remote.keep(&attempt.commit_oid)
    }

    async fn pause(&mut self, attempt: u32) -> Result<(), Error> {
        let settings = &self.store.workspace().settings;
        settings.git.check()?;
        pause(attempt, settings)
    }

    async fn rebuild(&mut self) -> Result<(), Error> {
        self.remote.rebuild()
    }

    async fn lock(&mut self, budget: LockBudget) -> Result<BoardWsLock<'a>, Error> {
        let cleanup = Deadline::after(CLEANUP_LOCK_TIMEOUT);
        let command = self.store.workspace().settings.git.deadline();
        let (deadline, cancel) = match budget {
            LockBudget::Round => self.waits.limits(self.store),
            LockBudget::Cleanup => (cleanup, None),
            LockBudget::Invalidation => (cleanup.min(command), None),
        };
        let lock = self.store.lock_ws(deadline, cancel)?;
        verify_binding_unchanged(lock.binding(), &self.binding)?;
        Ok(lock)
    }

    async fn seed_standing(
        &mut self,
        lock: &BoardWsLock<'a>,
        listing: &[TreeEntry],
    ) -> Result<SeedStanding, Error> {
        seed_standing(self.transport, lock.binding(), listing)
    }

    async fn prune(&mut self, lock: &BoardWsLock<'a>, listing: &[TreeEntry]) -> Result<(), Error> {
        prune_contradicted_published_state(self.store.dir(), lock, lock.binding(), listing)
    }

    async fn merge(
        &mut self,
        lock: &BoardWsLock<'a>,
        round: &RoundTip,
    ) -> Result<BoardMergeResult, Error> {
        merge_board_segments(
            self.remote,
            lock.workspace(),
            &round.oid,
            lock.binding(),
            &round.listing,
            BoardMergeScope::AllReplicas,
            &mut self.acc.merge,
        )
    }

    async fn record(
        &mut self,
        lock: &BoardWsLock<'a>,
        published: &PublishedState,
    ) -> Result<(), Error> {
        let meta = BoardMeta {
            last_sync: Some(self.store.workspace().settings.clock.real_utc_stamp()),
            published_state: Some(published.clone()),
        };
        Ok(lock.write_meta(&meta)?)
    }

    async fn record_nothing(&mut self, lock: &BoardWsLock<'a>) -> Result<(), Error> {
        let last_sync = BoardMeta::read(self.store.dir())
            .ok()
            .and_then(|meta| meta.last_sync);
        let meta = BoardMeta {
            last_sync,
            published_state: Some(PublishedState::empty_for(lock.binding())),
        };
        Ok(lock.write_meta(&meta)?)
    }

    async fn clear_dirty(&mut self, _lock: &BoardWsLock<'a>) {
        let _ = self.transport.clear_publication_dirty();
    }

    async fn build(&mut self, _lock: &BoardWsLock<'a>, tip: &Oid) -> Result<BoardBuiltTree, Error> {
        self.remote.stage(tip)
    }

    async fn validate(&mut self, lock: &BoardWsLock<'a>) -> Result<V::State, Error> {
        let progress = self.acc.merge.progress;
        self.validator
            .validate_after_merge(lock, self.direction, progress)
    }

    async fn commit(
        &mut self,
        lock: &BoardWsLock<'a>,
        tip: &Oid,
        tree: &Oid,
        digests: BTreeMap<String, SegmentDigest>,
        merged: &BoardMergeResult,
    ) -> Result<(UncertainPush, i64), Error> {
        let (ws, memo) = (lock.workspace(), self.remote.memo());
        let pushed = count_newly_pushed_lines(ws, memo, &digests, &merged.remote_lines)?;
        let attempt = UncertainPush {
            binding_epoch: self.binding.binding_epoch,
            endpoint: self.binding.endpoint.clone(),
            fetched_tip: Some(tip.clone()),
            commit_oid: self.remote.commit(Some(tip), tree)?,
            commit_published: build_published_state(lock.binding(), digests),
        };
        Ok((attempt, pushed))
    }

    async fn write_marker(
        &mut self,
        lock: &BoardWsLock<'a>,
        push: &UncertainPush,
    ) -> Result<(), Error> {
        Ok(lock.write_uncertain_push(push)?)
    }

    async fn clear_marker(&mut self, lock: &BoardWsLock<'a>) -> Result<(), Error> {
        Ok(lock.clear_uncertain_push()?)
    }
}
