use std::collections::BTreeMap;
use std::future::{pending, poll_fn};
use std::rc::Rc;
use std::task::Poll;

use beadroll_git::{Oid, TreeEntry};
use beadroll_store::{PublishedState, SegmentDigest, UncertainPush};

use super::super::ack::{prune_unlisted, standing_against};
use super::super::merge::BoardMergeResult;
use super::super::protocol::{Effects, LockBudget, RoundTip, SeedStanding, TipSource};
use super::super::pull::{BoardPublication, ReconciledUncertain, SeededTip};
use super::world::{
    Commit, Flying, Lock, Log, Property, STORES, Shared, Undone, commit_of, commit_oid, digests,
    holds, listing, take,
};
use crate::error::Error;
use crate::link::{BoardBuiltTree, BoardPushResult};

/// One command's effects on its store and the remote. Each waits for its turn, which is where
/// the schedule lets other commands run, or kills this one.
pub(super) struct Simulated {
    shared: Shared,
    store: usize,
    id: usize,
    attempts: Vec<Oid>,
    pushed: Vec<usize>,
    warned: bool,
    rejected: Option<(usize, usize)>,
    fetched: Option<usize>,
    unmarked: bool,
}

fn failed_write() -> Error {
    Error::Store(beadroll_store::Error::io_message("simulated".to_owned()))
}

impl Simulated {
    pub(super) fn new(shared: Shared, store: usize, id: usize) -> Self {
        Self {
            shared,
            store,
            id,
            attempts: Vec::new(),
            pushed: Vec::new(),
            warned: false,
            rejected: None,
            fetched: None,
            unmarked: false,
        }
    }

    pub(super) async fn turn(&self, effect: &str) {
        let mut waited = false;
        poll_fn(|_| match std::mem::replace(&mut waited, true) {
            true => Poll::Ready(()),
            false => Poll::Pending,
        })
        .await;
        let line = format!("#{} on store {}: {effect}", self.id, self.store);
        self.shared.borrow_mut().say(line);
    }

    async fn write(&self, effect: &str) -> Result<(), Error> {
        self.turn(effect).await;
        match self.shared.borrow_mut().fault("failed-write", 80) {
            true => Err(failed_write()),
            false => Ok(()),
        }
    }

    fn undone(&self, undone: Undone) -> bool {
        self.shared.borrow().undone == Some(undone)
    }

    fn round(&self, source: TipSource, tip: usize) -> RoundTip {
        RoundTip {
            source,
            oid: commit_oid(tip),
            listing: listing(&self.shared.borrow().commits[tip].log),
        }
    }

    /// `began` is the remote's tip, by its place in `tips`, when the exchange began.
    pub(super) fn answer(&self, publication: BoardPublication, answers_for: &Log, began: usize) {
        let mut world = self.shared.borrow_mut();
        let id = self.id;
        world.say(format!("#{id} answers {publication:?}"));
        let reached = (world.tips[began..].iter().flatten())
            .any(|tip| holds(&world.commits[*tip].log, answers_for));
        if publication == BoardPublication::Confirmed && !reached {
            let why = format!("#{id} answers for {answers_for:?}, which the remote never had");
            world.breaks(Property::ConfirmedReachedTheRemote, why);
        }
        let left = world.stores[self.store].marker.as_ref();
        let own = left.is_some_and(|marker| self.attempts.contains(&marker.commit_oid));
        if publication == BoardPublication::Unconfirmed && own && !self.warned {
            let why = format!("#{id} left its push on record, and says it cannot have landed");
            world.breaks(Property::UnconfirmedLeavesNoMarker, why);
        }
        let landable = self.pushed.iter().find(|push| {
            let flies = |flying: &Flying| flying.commit == **push;
            world.tips.contains(&Some(**push)) || world.flying.iter().any(flies)
        });
        if publication == BoardPublication::Unconfirmed
            && let Some(push) = landable
        {
            let why = format!("#{id} pushed {push}, which landed or still can");
            world.breaks(Property::UnconfirmedCannotLand, why);
        }
        if !world.faults && publication != BoardPublication::Confirmed {
            let why = format!("#{id} had no fault to blame");
            world.breaks(Property::SettledSyncConfirms, why);
        }
    }

    /// A lease that lost once is only worth another push if the remote came back to it.
    fn check_lease(&mut self, lease: usize) {
        let mut world = self.shared.borrow_mut();
        if let Some((lost, at)) = self.rejected
            && lost == lease
            && !world.tips[at..].contains(&Some(lease))
        {
            let why = format!("#{} pushes again on {lease}, which had moved on", self.id);
            world.breaks(Property::RetrySeesTheRemoteMove, why);
        }
        if world.tip() != Some(lease) {
            self.rejected = Some((lease, world.tips.len() - 1));
        }
    }

    /// The answer of a push, or none when the command is killed before it hears one.
    fn pushed_now(&mut self, attempt: &UncertainPush) -> Option<BoardPushResult> {
        let commit = commit_of(&attempt.commit_oid);
        let lease = commit_of(attempt.fetched_tip.as_ref().expect("an exchange's lease"));
        self.check_lease(lease);
        let mut world = self.shared.borrow_mut();
        let uncertain = |undone: Option<Undone>| match undone {
            Some(Undone::UncertainAnswer) => BoardPushResult::Refused {
                message: "simulated".to_owned(),
            },
            _ => BoardPushResult::Uncertain {
                message: "simulated".to_owned(),
                error: None,
            },
        };
        let undone = world.undone;
        let fault = match world.faults && world.tape.once_in(3) {
            true => world.tape.below(8),
            false => 0,
        };
        if !matches!(fault, 5..=6) {
            self.pushed.push(commit);
        }
        let flying = Flying {
            lease,
            commit,
            store: self.store,
            displaced: false,
        };
        Some(match fault {
            1 => {
                world.note("lost-reply");
                world.land(lease, commit);
                uncertain(undone)
            }
            2 => {
                world.note("held-push");
                world.flying.push(flying);
                uncertain(undone)
            }
            3 => {
                world.note("lost-push");
                uncertain(undone)
            }
            4 => {
                world.note("killed-in-push");
                world.flying.push(flying);
                world.killed = true;
                return None;
            }
            5 => {
                world.note("damaged-before-push");
                BoardPushResult::FailedBeforeStart(Error::SyncRepoDamaged("simulated".to_owned()))
            }
            6 => {
                world.note("refused");
                BoardPushResult::Refused {
                    message: "simulated".to_owned(),
                }
            }
            7 => {
                world.note("rejected-in-place");
                BoardPushResult::Rejected
            }
            _ if world.land(lease, commit) => {
                world.show(self.store, Some(commit));
                BoardPushResult::Ok
            }
            _ => BoardPushResult::Rejected,
        })
    }
}

impl Effects for Simulated {
    type WsLock = Lock;
    type State = ();

    fn observe(&mut self, _state: Option<&()>) {}

    fn after_unlock(&mut self) {}

    fn warn(&mut self, message: String) {
        self.warned = true;
        self.shared
            .borrow_mut()
            .say(format!("    warns: {message}"));
    }

    async fn marker(&mut self) -> Result<Option<UncertainPush>, Error> {
        self.turn("read marker").await;
        Ok(self.shared.borrow().stores[self.store].marker.clone())
    }

    async fn reuse(&mut self, seed: SeededTip) -> Result<Option<RoundTip>, Error> {
        self.turn("reuse seed").await;
        let tip = commit_of(seed.tip());
        let cached = self.shared.borrow().stores[self.store].cached == Some(tip);
        Ok(cached.then(|| self.round(TipSource::Seeded, tip)))
    }

    async fn ready_fetch(&mut self) -> Result<(), Error> {
        self.turn("ready fetch").await;
        match self.shared.borrow_mut().fault("damaged-before-fetch", 60) {
            true => Err(Error::SyncRepoDamaged("simulated".to_owned())),
            false => Ok(()),
        }
    }

    async fn mark_dirty(&mut self) -> Result<(), Error> {
        self.unmarked = false;
        if let Err(error) = self.write("mark dirty").await {
            self.unmarked = true;
            return Err(error);
        }
        if !self.undone(Undone::DirtyMark) {
            self.shared.borrow_mut().stores[self.store].dirty = true;
        }
        Ok(())
    }

    async fn fetch(&mut self) -> Result<RoundTip, Error> {
        self.turn("fetch").await;
        if self.shared.borrow_mut().fault("unreachable", 12) {
            return Err(Error::RemoteUnreachable("simulated".to_owned()));
        }
        let tip = self.shared.borrow().tip();
        self.shared.borrow_mut().show(self.store, tip);
        let Some(mut tip) = tip else {
            return Err(Error::ManifestMissing("simulated".to_owned()));
        };
        self.shared.borrow_mut().stores[self.store].cached = Some(tip);
        if self.undone(Undone::FetchAfterRejection) && self.rejected.is_some() {
            tip = self.fetched.unwrap_or(tip);
        }
        self.fetched = Some(tip);
        Ok(self.round(TipSource::Fetched, tip))
    }

    /// As `invalidate_after_failed_fetch` does, whose writes pull and rekey share.
    async fn fetch_failed(&mut self, error: Error) -> Error {
        if !self.unmarked && !matches!(error, Error::ManifestMissing(_)) {
            return error;
        }
        let ws = Rc::clone(&self.shared.borrow().stores[self.store].ws);
        let _lock = take(ws, LockBudget::Cleanup).await;
        if self.write("record no publication").await.is_err() {
            return error;
        }
        let empty = self.shared.borrow().published(&[0; STORES]);
        self.shared.borrow_mut().stores[self.store]
            .meta
            .published_state = Some(empty);
        if !self.unmarked && self.write("clear dirty").await.is_ok() {
            self.shared.borrow_mut().stores[self.store].dirty = false;
        }
        error
    }

    async fn reconcile(&mut self, tip: &Oid) -> Result<ReconciledUncertain, Error> {
        self.turn("reconcile").await;
        let world = self.shared.borrow();
        let marker = world.stores[self.store].marker.as_ref();
        Ok(marker.map_or(ReconciledUncertain::None, |marker| {
            world.reconciled(marker, tip)
        }))
    }

    async fn push(&mut self, attempt: &UncertainPush) -> BoardPushResult {
        self.turn("push").await;
        match self.pushed_now(attempt) {
            Some(answer) => answer,
            None => pending().await,
        }
    }

    async fn keep_pushed(&mut self, attempt: &UncertainPush) -> Result<(), Error> {
        self.write("keep pushed ref").await?;
        let commit = commit_of(&attempt.commit_oid);
        self.shared.borrow_mut().stores[self.store].cached = Some(commit);
        Ok(())
    }

    async fn pause(&mut self, _attempt: u32) -> Result<(), Error> {
        self.turn("pause").await;
        match self.shared.borrow_mut().fault("cancelled-in-pause", 5) {
            true => Err(Error::Store(beadroll_store::Error::Cancelled)),
            false => Ok(()),
        }
    }

    async fn rebuild(&mut self) -> Result<(), Error> {
        self.turn("rebuild sync.git").await;
        self.shared.borrow_mut().stores[self.store].cached = None;
        Ok(())
    }

    async fn lock(&mut self, budget: LockBudget) -> Result<Lock, Error> {
        self.turn("take ws.lock").await;
        if self.shared.borrow_mut().fault("busy-lock", 40) {
            return Err(Error::Store(beadroll_store::Error::Timeout));
        }
        let ws = Rc::clone(&self.shared.borrow().stores[self.store].ws);
        Ok(take(ws, budget).await)
    }

    async fn seed_standing(
        &mut self,
        _lock: &Lock,
        listing: &[TreeEntry],
    ) -> Result<SeedStanding, Error> {
        self.turn("weigh seed").await;
        let world = self.shared.borrow();
        let store = &world.stores[self.store];
        Ok(match store.dirty {
            true => SeedStanding::Contradicted,
            false => standing_against(&store.meta, &world.binding, listing),
        })
    }

    async fn prune(&mut self, _lock: &Lock, listing: &[TreeEntry]) -> Result<(), Error> {
        self.write("prune publication").await?;
        if self.undone(Undone::DigestsBeforePush) {
            return Ok(());
        }
        let world = &mut *self.shared.borrow_mut();
        prune_unlisted(&mut world.stores[self.store].meta, &world.binding, listing);
        Ok(())
    }

    async fn merge(&mut self, _lock: &Lock, round: &RoundTip) -> Result<BoardMergeResult, Error> {
        let theirs = self.shared.borrow().commits[commit_of(&round.oid)].log;
        for (replica, theirs) in theirs.into_iter().enumerate() {
            let ours = self.shared.borrow().stores[self.store].log[replica];
            if theirs > ours {
                self.write("merge a segment").await?;
                self.shared.borrow_mut().stores[self.store].log[replica] = theirs;
            }
        }
        Ok(BoardMergeResult {
            published_state: self.shared.borrow().published(&theirs),
            remote_lines: BTreeMap::new(),
        })
    }

    async fn record(&mut self, lock: &Lock, published: &PublishedState) -> Result<(), Error> {
        self.write("record publication").await?;
        if lock.budget == LockBudget::Cleanup || !self.undone(Undone::DigestsBeforePush) {
            let store = &mut self.shared.borrow_mut().stores[self.store];
            store.meta.published_state = Some(published.clone());
        }
        Ok(())
    }

    async fn clear_dirty(&mut self, _lock: &Lock) {
        if self.write("clear dirty").await.is_ok() {
            self.shared.borrow_mut().stores[self.store].dirty = false;
        }
    }

    async fn build(&mut self, _lock: &Lock, tip: &Oid) -> Result<BoardBuiltTree, Error> {
        self.turn("build tree").await;
        let world = self.shared.borrow();
        let log = world.stores[self.store].log;
        let theirs = world.commits[commit_of(tip)].log;
        let own_only = world.undone == Some(Undone::OthersEvents);
        if log == theirs || (own_only && log[self.store] == theirs[self.store]) {
            return Ok(BoardBuiltTree::Unchanged);
        }
        Ok(BoardBuiltTree::Changed {
            tree: tip.clone(),
            digests: digests(&log),
        })
    }

    async fn validate(&mut self, _lock: &Lock) -> Result<(), Error> {
        self.turn("validate").await;
        let mut world = self.shared.borrow_mut();
        if world.fault("cancelled-validation", 40) {
            return Err(Error::Store(beadroll_store::Error::Cancelled));
        }
        match world.fault("invalid-board", 60) {
            true => Err(Error::Validation("simulated".to_owned())),
            false => Ok(()),
        }
    }

    async fn commit(
        &mut self,
        _lock: &Lock,
        tip: &Oid,
        _tree: &Oid,
        digests: BTreeMap<String, SegmentDigest>,
        merged: &BoardMergeResult,
    ) -> Result<(UncertainPush, i64), Error> {
        self.turn("commit").await;
        let mut world = self.shared.borrow_mut();
        let log = world.stores[self.store].log;
        world.commits.push(Commit {
            parent: Some(commit_of(tip)),
            log,
        });
        let attempt = UncertainPush {
            binding_epoch: world.binding.binding_epoch,
            endpoint: world.binding.endpoint.clone(),
            fetched_tip: Some(tip.clone()),
            commit_oid: commit_oid(world.commits.len() - 1),
            commit_published: PublishedState {
                pin: merged.published_state.pin.clone(),
                segments: digests,
            },
        };
        self.attempts.push(attempt.commit_oid.clone());
        Ok((attempt, 0))
    }

    async fn write_marker(&mut self, lock: &Lock, push: &UncertainPush) -> Result<(), Error> {
        self.write("write marker").await?;
        let marker = match lock.budget {
            LockBudget::Round if self.undone(Undone::Marker) => return Ok(()),
            LockBudget::Cleanup if self.undone(Undone::PriorMarker) => None,
            _ => Some(push.clone()),
        };
        self.shared.borrow_mut().stores[self.store].marker = marker;
        Ok(())
    }

    async fn clear_marker(&mut self, _lock: &Lock) -> Result<(), Error> {
        self.write("clear marker").await?;
        self.shared.borrow_mut().stores[self.store].marker = None;
        Ok(())
    }
}
