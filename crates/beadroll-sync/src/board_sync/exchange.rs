use std::collections::BTreeMap;
use std::pin::pin;
use std::sync::Arc;
use std::task::{Context, Poll, Waker};

use beadroll_git::{Cancel, Deadline, Oid, TreeEntry};
use beadroll_store::{
    BoardBinding, BoardMeta, BoardStore, BoardTransportLock, BoardWsLock, PublishedState,
    SegmentDigest, UncertainPush,
};

use super::BoardValidator;
use super::ack::{
    CLEANUP_LOCK_TIMEOUT, ExchangeAccum, FetchMark, TipChange, build_published_state,
    invalidate_after_failed_fetch, mark_before_fetch, prune_contradicted_published_state,
    seed_standing,
};
use super::merge::{
    BoardMergeResult, BoardMergeScope, count_newly_pushed_lines, merge_board_segments,
};
use super::protocol::{self, Effects, Ended, LockBudget, RoundTip, SeedStanding, TipSource};
use super::pull::{
    BoardPublication, ReconciledUncertain, SeededTip, fetch_and_list, reconcile_uncertain_push,
    recover_pending_rekey_under_transport, verify_binding_unchanged,
};
use super::remote::BoardRemote;
use crate::error::Error;
use crate::link::{BoardBuiltTree, BoardPushResult, Link, SyncDirection};
use crate::synchronise::pause;

pub use super::ack::{BoardExchangeFailure, BoardExchangeOutcome};

fn exchange_conflict_error(store: &BoardStore, remote: &dyn BoardRemote) -> Error {
    Error::SyncConflict(format!(
        "the remote board kept moving; run `{}` again{}",
        store.sync_command(),
        remote.conflict_detail()
    ))
}

fn uncertain_push_error(store: &BoardStore, message: &str) -> Error {
    Error::RemoteUnreachable(format!(
        "the push did not complete; nothing was lost, run `{}` again \
         once the cause is fixed: {message}",
        store.sync_command()
    ))
}

fn refused_push_error(binding: &BoardBinding, message: &str) -> Error {
    Error::RemoteRefused(format!(
        "the remote refuses bead's update of {}; nothing was lost, and retrying will not \
         help until the remote allows it: {message}",
        binding.ref_name
    ))
}

pub fn exchange_board<V: BoardValidator>(
    store: &BoardStore,
    validator: &mut V,
    seeded: Option<SeededTip>,
    lock_deadline: Deadline,
) -> Result<BoardExchangeOutcome<V::State>, Box<BoardExchangeFailure>> {
    exchange_board_observed(store, validator, seeded, lock_deadline, |_, _| {})
}

/// `exchange_board`, showing `observe` the state each round validated.
pub(crate) fn exchange_board_observed<V: BoardValidator>(
    store: &BoardStore,
    validator: &mut V,
    seeded: Option<SeededTip>,
    lock_deadline: Deadline,
    observe: impl FnMut(&BoardBinding, Option<&V::State>),
) -> Result<BoardExchangeOutcome<V::State>, Box<BoardExchangeFailure>> {
    let mut acc = ExchangeAccum::default();
    let git_env = &store.workspace().settings.git;
    let deadline = lock_deadline.min(git_env.deadline());
    let cancel = git_env.cancellation().map(Arc::as_ref);
    let transport_lock = match store.lock_transport(deadline, cancel) {
        Ok(lock) => lock,
        Err(err) => return Err(acc.fail(err.into(), BoardPublication::Unconfirmed, None)),
    };
    if let Err(err) =
        recover_pending_rekey_under_transport(store, &transport_lock, deadline, cancel)
    {
        return Err(acc.fail(err, BoardPublication::Unconfirmed, None));
    }
    let mut link = match Link::new_board(&transport_lock, SyncDirection::Exchange) {
        Ok(link) => link,
        Err(err) => {
            acc.binding = Some(transport_lock.binding().clone());
            return Err(acc.fail(err, BoardPublication::Unconfirmed, None));
        }
    };
    let on = OnStore::new(
        &transport_lock,
        &mut link,
        validator,
        observe,
        deadline,
        cancel,
    );
    on.exchange(seeded)
}

/// No effect on a store suspends, so the first poll completes the exchange.
fn completed<T>(exchange: impl Future<Output = T>) -> Option<T> {
    match pin!(exchange).poll(&mut Context::from_waker(Waker::noop())) {
        Poll::Ready(ended) => Some(ended),
        Poll::Pending => None,
    }
}

/// One exchange of a store with a remote, under the store's transport.lock.
pub(super) struct OnStore<'a, V, O> {
    store: &'a BoardStore,
    transport: &'a BoardTransportLock<'a>,
    binding: BoardBinding,
    remote: &'a mut (dyn BoardRemote + 'a),
    mark: FetchMark,
    validator: &'a mut V,
    observe: O,
    acc: ExchangeAccum,
    deadline: Deadline,
    cancel: Option<&'a Cancel>,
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
        deadline: Deadline,
        cancel: Option<&'a Cancel>,
    ) -> Self {
        let binding = transport.binding().clone();
        Self {
            store: transport.store(),
            transport,
            remote,
            mark: FetchMark::Untouched,
            validator,
            observe,
            acc: ExchangeAccum {
                binding: Some(binding.clone()),
                ..ExchangeAccum::default()
            },
            binding,
            deadline,
            cancel,
        }
    }

    pub(super) fn exchange(
        mut self,
        seeded: Option<SeededTip>,
    ) -> Result<BoardExchangeOutcome<V::State>, Box<BoardExchangeFailure>> {
        let last_seen = self.remote.last_seen();
        let seeded = seeded.filter(|seed| seed.matches(&self.binding));
        let ended = completed(protocol::exchange(&mut self, seeded));
        self.finish(ended, last_seen.as_ref())
    }
}

impl<V: BoardValidator, O> OnStore<'_, V, O> {
    fn finish(
        self,
        ended: Option<Ended<V::State>>,
        initial_tip: Option<&Oid>,
    ) -> Result<BoardExchangeOutcome<V::State>, Box<BoardExchangeFailure>> {
        let Some(ended) = ended else {
            let error = Error::Validation("a board exchange was suspended".to_owned());
            let rebuilt = self.remote.rebuilt();
            return Err((self.acc).fail(error, BoardPublication::Unknown, rebuilt));
        };
        let publication = ended.publication();
        let env = &self.store.workspace().settings.git;
        let error = match ended {
            Ended::Unchanged {
                tip,
                state,
                attempts,
            } => {
                let change = if initial_tip == Some(&tip) {
                    TipChange::Same
                } else {
                    TipChange::Advanced
                };
                let seen = (tip, self.binding);
                return (self.acc).finish(self.remote, env, attempts, change, state, seen);
            }
            Ended::Pushed {
                ready,
                state,
                attempts,
            } => {
                let change = TipChange::Pushed(ready.pushed);
                let accepted = (ready.attempt.commit_oid, self.binding);
                return (self.acc).finish(self.remote, env, attempts, change, state, accepted);
            }
            Ended::Failed { error, .. } => error,
            Ended::Refused(message) => refused_push_error(&self.binding, &message),
            Ended::Uncertain(message) => uncertain_push_error(self.store, &message),
            Ended::Contended => exchange_conflict_error(self.store, self.remote),
        };
        Err(self.acc.fail(error, publication, self.remote.rebuilt()))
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
        self.mark = FetchMark::Untouched;
        self.remote.ready()
    }

    async fn mark_dirty(&mut self) -> Result<(), Error> {
        mark_before_fetch(self.transport, &mut self.mark)
    }

    async fn fetch(&mut self) -> Result<RoundTip, Error> {
        let (oid, listing) = fetch_and_list(self.remote, &self.binding)?;
        Ok(RoundTip {
            source: TipSource::Fetched,
            oid,
            listing,
        })
    }

    async fn fetch_failed(&mut self, error: Error) -> Error {
        let (transport, mark) = (self.transport, self.mark);
        invalidate_after_failed_fetch(transport, self.remote, &self.binding, mark, error)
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
        let (deadline, cancel) = match budget {
            LockBudget::Round => (self.deadline, self.cancel),
            LockBudget::Cleanup => (Deadline::after(CLEANUP_LOCK_TIMEOUT), None),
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

    async fn clear_dirty(&mut self, _lock: &BoardWsLock<'a>) {
        let _ = self.transport.clear_publication_dirty();
    }

    async fn build(&mut self, _lock: &BoardWsLock<'a>, tip: &Oid) -> Result<BoardBuiltTree, Error> {
        self.remote.stage(tip)
    }

    async fn validate(&mut self, lock: &BoardWsLock<'a>) -> Result<V::State, Error> {
        let progress = self.acc.merge.progress;
        self.validator
            .validate_after_merge(lock, SyncDirection::Exchange, progress)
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
            commit_oid: self.remote.commit(tip, tree)?,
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
