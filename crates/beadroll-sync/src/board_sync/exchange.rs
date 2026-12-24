use std::collections::BTreeMap;
use std::pin::pin;
use std::sync::Arc;
use std::task::{Context, Poll, Waker};

use beadroll_git::{Cancel, Deadline, Oid, TreeEntry};
use beadroll_store::{
    BoardBinding, BoardMeta, BoardStore, BoardWsLock, PublishedState, SegmentDigest, UncertainPush,
};

use super::BoardValidator;
use super::ack::{
    CLEANUP_LOCK_TIMEOUT, ExchangeAccum, TipChange, build_published_state,
    invalidate_after_failed_fetch, prune_contradicted_published_state, seed_standing,
};
use super::merge::{
    BoardMergeResult, BoardMergeScope, count_newly_pushed_lines, merge_board_segments,
};
use super::protocol::{self, Effects, Ended, LockBudget, RoundTip, SeedStanding, TipSource};
use super::pull::{
    BoardPublication, ReconciledUncertain, SeededTip, fetch_and_list, reconcile_uncertain_push,
    recover_pending_rekey_under_transport, reuse_seeded_tip, verify_binding_unchanged,
};
use crate::error::Error;
use crate::link::{BoardBuiltTree, BoardPushResult, Link, SyncDirection};
use crate::synchronise::{conflict_detail, pause};

pub use super::ack::{BoardExchangeFailure, BoardExchangeOutcome};

fn exchange_conflict_error(link: &Link<'_>) -> Error {
    Error::SyncConflict(format!(
        "the remote board kept moving; run `{}` again{}",
        link.board_sync_command(),
        conflict_detail(link)
    ))
}

fn uncertain_push_error(link: &Link<'_>, message: &str) -> Error {
    Error::RemoteUnreachable(format!(
        "the push did not complete; nothing was lost, run `{}` again \
         once the cause is fixed: {message}",
        link.board_sync_command()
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
    let binding = transport_lock.binding().clone();
    acc.binding = Some(binding.clone());
    let link = match Link::new_board(&transport_lock, SyncDirection::Exchange) {
        Ok(link) => link,
        Err(err) => return Err(acc.fail(err, BoardPublication::Unconfirmed, None)),
    };
    let initial_tip = link.remote_ref_tip().ok().flatten();
    let seeded = seeded.filter(|seed| seed.matches(&binding));
    let mut on = OnStore {
        store,
        binding,
        link,
        validator,
        observe,
        acc,
        deadline,
        cancel,
    };
    let ended = completed(protocol::exchange(&mut on, seeded));
    on.finish(ended, initial_tip.as_ref())
}

/// No effect on a store suspends, so the first poll completes the exchange.
fn completed<T>(exchange: impl Future<Output = T>) -> Option<T> {
    match pin!(exchange).poll(&mut Context::from_waker(Waker::noop())) {
        Poll::Ready(ended) => Some(ended),
        Poll::Pending => None,
    }
}

struct OnStore<'a, V, O> {
    store: &'a BoardStore,
    binding: BoardBinding,
    link: Link<'a>,
    validator: &'a mut V,
    observe: O,
    acc: ExchangeAccum,
    deadline: Deadline,
    cancel: Option<&'a Cancel>,
}

impl<V: BoardValidator, O> OnStore<'_, V, O> {
    fn finish(
        mut self,
        ended: Option<Ended<V::State>>,
        initial_tip: Option<&Oid>,
    ) -> Result<BoardExchangeOutcome<V::State>, Box<BoardExchangeFailure>> {
        let Some(ended) = ended else {
            let error = Error::Validation("a board exchange was suspended".to_owned());
            return Err((self.acc).fail(
                error,
                BoardPublication::Unknown,
                self.link.rebuilt.clone(),
            ));
        };
        let publication = ended.publication();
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
                let link = &mut self.link;
                return (self.acc).finish(link, attempts, change, state, (tip, self.binding));
            }
            Ended::Pushed {
                ready,
                state,
                attempts,
            } => {
                let change = TipChange::Pushed(ready.pushed);
                let accepted = (ready.attempt.commit_oid, self.binding);
                return (self.acc).finish(&mut self.link, attempts, change, state, accepted);
            }
            Ended::Failed { error, .. } => error,
            Ended::Refused(message) => refused_push_error(&self.binding, &message),
            Ended::Uncertain(message) => uncertain_push_error(&self.link, &message),
            Ended::Contended => exchange_conflict_error(&self.link),
        };
        Err(self.acc.fail(error, publication, self.link.rebuilt.clone()))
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
        let listing = reuse_seeded_tip(&mut self.link, seed.tip())?;
        Ok(listing.map(|listing| RoundTip {
            source: TipSource::Seeded,
            oid: seed.tip().clone(),
            listing,
        }))
    }

    async fn ready_fetch(&mut self) -> Result<(), Error> {
        self.link.ready_fetch()
    }

    async fn mark_dirty(&mut self) -> Result<(), Error> {
        self.link.mark_board_pre_fetch_dirty()
    }

    async fn fetch(&mut self) -> Result<RoundTip, Error> {
        let (oid, listing) = fetch_and_list(&mut self.link, &self.binding)?;
        Ok(RoundTip {
            source: TipSource::Fetched,
            oid,
            listing,
        })
    }

    async fn fetch_failed(&mut self, error: Error) -> Error {
        invalidate_after_failed_fetch(self.store, &mut self.link, &self.binding, error)
    }

    async fn reconcile(&mut self, tip: &Oid) -> Result<ReconciledUncertain, Error> {
        reconcile_uncertain_push(&mut self.link, &self.binding, tip, self.store.dir())
    }

    async fn push(&mut self, attempt: &UncertainPush) -> BoardPushResult {
        self.link
            .push_board_commit(&attempt.commit_oid, attempt.fetched_tip.as_ref())
    }

    async fn keep_pushed(&mut self, attempt: &UncertainPush) -> Result<(), Error> {
        if self.link.env().check().is_err() {
            return Ok(());
        }
        self.link.keep_published_board(&attempt.commit_oid)
    }

    async fn pause(&mut self, attempt: u32) -> Result<(), Error> {
        self.link.env().check()?;
        pause(attempt, &self.store.workspace().settings)
    }

    async fn rebuild(&mut self) -> Result<(), Error> {
        self.link.rebuild()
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
        seed_standing(self.store.dir(), &self.link, lock.binding(), listing)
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
            &mut self.link,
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
        if let Some(transport_lock) = self.link.board_transport_lock() {
            let _ = transport_lock.clear_publication_dirty();
        }
    }

    async fn build(&mut self, _lock: &BoardWsLock<'a>, tip: &Oid) -> Result<BoardBuiltTree, Error> {
        self.link.build_board_tree(tip)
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
        let pushed = count_newly_pushed_lines(&mut self.link, &digests, &merged.remote_lines)?;
        let attempt = UncertainPush {
            binding_epoch: self.binding.binding_epoch,
            endpoint: self.binding.endpoint.clone(),
            fetched_tip: Some(tip.clone()),
            commit_oid: self.link.build_board_commit(Some(tip), tree, "sync")?,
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
