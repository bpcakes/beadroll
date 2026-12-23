use std::cell::Cell;
use std::collections::BTreeMap;
use std::future::{pending, poll_fn};
use std::rc::Rc;
use std::task::Poll;

use beadroll_git::{Oid, TreeEntry};
use beadroll_store::{PublishedState, SegmentDigest, UncertainPush};

use super::super::ack::{Pruning, prune_unlisted, standing_against};
use super::super::merge::BoardMergeResult;
use super::super::protocol::{Effects, Ended, LockBudget, RoundTip, SeedStanding, TipSource};
use super::super::pull::{BoardPublication, ReconciledUncertain, SeededTip};
use super::world::{
    Commit, Flying, Lock, Log, Property, STORES, Shared, Undone, World, commit_oid, digests, holds,
    listing, number_of, take, tree_oid,
};
use crate::error::Error;
use crate::link::{BoardBuiltTree, BoardPushResult};
use crate::synchronise::ROUNDS;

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
    rejections: u32,
    /// The push whose answer left it open whether it lands.
    uncertain: Option<Oid>,
    /// What the exchange has to answer, once an effect leaves it nothing else to do.
    ends: Option<BoardPublication>,
    rebuilt: bool,
    /// Whether the publication has been recorded since ws.lock was taken.
    recorded: bool,
    fetched: Option<usize>,
    unmarked: bool,
    /// Whether the remote has been asked, by a fetch or an accepted push.
    asked: bool,
    failed: Cell<bool>,
    /// Whether validation still holds what it defers until ws.lock is released.
    deferred: bool,
    /// What this round has validated, and what the observer was shown last.
    validated: Option<Log>,
    shown: Option<Log>,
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
            rejections: 0,
            uncertain: None,
            ends: None,
            rebuilt: false,
            recorded: false,
            fetched: None,
            unmarked: false,
            asked: false,
            failed: Cell::new(false),
            deferred: false,
            validated: None,
            shown: None,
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
            true => {
                self.failed.set(true);
                Err(failed_write())
            }
            false => Ok(()),
        }
    }

    /// Damage to `sync.git` ends the exchange only after a rebuild, any other error at once.
    fn ended_by(&mut self, error: Error) -> Error {
        if self.rebuilt || !matches!(error, Error::SyncRepoDamaged(_)) {
            self.ends.get_or_insert(BoardPublication::Unconfirmed);
        }
        error
    }

    /// A write that fails while cleaning up only earns a warning.
    async fn write_under(&mut self, lock: &Lock, effect: &str) -> Result<(), Error> {
        let written = self.write(effect).await;
        match lock.budget {
            LockBudget::Round => written.map_err(|error| self.ended_by(error)),
            LockBudget::Cleanup => written,
        }
    }

    /// Reads or writes `sync.git`, which may turn out to be damaged.
    async fn git(&mut self, effect: &str) -> Result<(), Error> {
        self.turn(effect).await;
        if !self.shared.borrow_mut().fault("damaged-in-place", 150) {
            return Ok(());
        }
        let error = self.shared.borrow_mut().damage(self.store);
        Err(self.ended_by(error))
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
        if publication != self.ends.unwrap_or(BoardPublication::Confirmed) {
            let why = format!("#{id} answers {publication:?}, ended by {:?}", self.ends);
            world.breaks(Property::AnswersWhatEndedIt, why);
        }
        let reached = (world.tips[began..].iter().flatten())
            .any(|tip| holds(&world.commits[*tip].log, answers_for));
        if publication == BoardPublication::Confirmed && !(reached && self.asked) {
            let asked = self.asked;
            let why = format!("#{id} answers for {answers_for:?}: {reached}, asked: {asked}");
            world.breaks(Property::ConfirmedReachedTheRemote, why);
        }
        self.check_settled(&mut world, publication);
        let marker = world.stores[self.store].marker.as_ref();
        let left = marker.map(|marker| marker.commit_oid.clone());
        let own = left
            .as_ref()
            .is_some_and(|left| self.attempts.contains(left));
        if publication == BoardPublication::Unconfirmed && own && !self.warned {
            let why = format!("#{id} left its push on record, and says it cannot have landed");
            world.breaks(Property::UnconfirmedLeavesNoMarker, why);
        }
        let unsure = self.uncertain.is_some() && left == self.uncertain;
        if publication == BoardPublication::Unknown && !unsure {
            let why = format!("#{id} does not know, and has {left:?} on record");
            world.breaks(Property::PushIsOnRecord, why);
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

    /// Every round but the last was rejected, and the state and the tip of an answer are those of
    /// the board the remote then had.
    pub(super) fn check_ended(&self, ended: &Ended<Log>) {
        let mut world = self.shared.borrow_mut();
        let (rounds, answered) = match ended {
            Ended::Unchanged {
                tip,
                state,
                attempts,
            } => (*attempts, Some((tip, state))),
            Ended::Pushed {
                ready,
                state,
                attempts,
            } => (*attempts, Some((&ready.attempt.commit_oid, state))),
            Ended::Contended => (ROUNDS + 1, None),
            _ => return,
        };
        if rounds != self.rejections + 1 {
            let why = format!("#{}: {rounds} for {} rejections", self.id, self.rejections);
            world.breaks(Property::RoundsAreCounted, why);
        }
        let Some((tip, state)) = answered else { return };
        let (tip, seen) = (number_of(tip), world.stores[self.store].seen);
        let log = world.commits[tip].log;
        if seen != Some(tip) || log != *state {
            let why = format!("#{}: {state:?}, {tip} of {seen:?} holds {log:?}", self.id);
            world.breaks(Property::AnswersWithWhatItPublished, why);
        }
    }

    /// A confirmed exchange has recorded what the remote now holds, and leaves a marker only for an
    /// earlier push that is still on its way. Without a warning, only a dirty mark and an earlier
    /// marker may outlast a write that failed.
    fn check_settled(&self, world: &mut World, publication: BoardPublication) {
        let store = &world.stores[self.store];
        let Some(seen) = store.seen else { return };
        let confirmed = publication == BoardPublication::Confirmed;
        if !confirmed || self.warned || store.log != world.commits[seen].log {
            return;
        }
        let excused = self.failed.get();
        let settled = store.marker.as_ref().is_none_or(|marker| {
            let judged = world.reconciled(marker, &commit_oid(seen));
            matches!(judged, ReconciledUncertain::StillInFlight(_))
                || (excused && !self.attempts.contains(&marker.commit_oid))
        });
        if !settled || !world.on_record(store) || (store.dirty && !excused) {
            let why = format!("#{}: dirty {}, {:?}", self.id, store.dirty, store.marker);
            world.breaks(Property::ConfirmedLeavesNothingToSettle, why);
        }
    }

    /// A lease that lost once is only worth another push if the remote came back to it.
    fn check_lease(&self, lease: usize) {
        let mut world = self.shared.borrow_mut();
        if let Some((lost, at)) = self.rejected
            && lost == lease
            && !world.tips[at..].contains(&Some(lease))
        {
            let why = format!("#{} pushes again on {lease}, which had moved on", self.id);
            world.breaks(Property::RetrySeesTheRemoteMove, why);
        }
    }

    fn holds_ws_lock(&self) -> bool {
        self.shared.borrow().stores[self.store].ws.get() == Some(self.id)
    }

    /// What has to be done before the remote is asked, or the command answered.
    pub(super) fn check_handed_on(&self, before: &str) {
        let id = self.id;
        if self.holds_ws_lock() {
            let why = format!("#{id} holds ws.lock at its {before}");
            (self.shared.borrow_mut()).breaks(Property::NoNetworkUnderWsLock, why);
        }
        if self.deferred {
            let why = format!("#{id} still holds what it deferred at its {before}");
            (self.shared.borrow_mut()).breaks(Property::ValidatedStateIsHandedOn, why);
        }
    }

    /// The observer has the state of the round that ends, or knows that it has none.
    pub(super) fn check_shown(&self, before: &str) {
        let (shown, validated) = (self.shown, self.validated);
        if shown != validated {
            let why = format!("#{} showed {shown:?} for {validated:?}: {before}", self.id);
            (self.shared.borrow_mut()).breaks(Property::ValidatedStateIsHandedOn, why);
        }
    }

    fn begin_round(&mut self) {
        self.check_shown("round");
        self.check_goes_on("another round");
        self.validated = None;
    }

    fn check_goes_on(&self, to: &str) {
        if let Some(ends) = self.ends {
            let why = format!("#{} goes on to {to}, and had to answer {ends:?}", self.id);
            (self.shared.borrow_mut()).breaks(Property::GoesOnOnlyToRetry, why);
        }
    }

    /// What the answer of a push leaves the exchange to do.
    fn hear(&mut self, attempt: &UncertainPush, answer: &BoardPushResult) {
        match answer {
            BoardPushResult::Ok => self.ends = Some(BoardPublication::Confirmed),
            BoardPushResult::Refused { .. } => self.ends = Some(BoardPublication::Unconfirmed),
            BoardPushResult::Uncertain { .. } => {
                self.uncertain = Some(attempt.commit_oid.clone());
                self.ends = Some(BoardPublication::Unknown);
            }
            BoardPushResult::Rejected => {
                self.rejections += 1;
                if self.rejections == ROUNDS {
                    self.ends = Some(BoardPublication::Unconfirmed);
                }
                let lease = number_of(attempt.fetched_tip.as_ref().expect("an exchange's lease"));
                let world = self.shared.borrow();
                if world.tip() != Some(lease) {
                    self.rejected = Some((lease, world.tips.len() - 1));
                }
            }
            BoardPushResult::FailedBeforeStart(_) if self.rebuilt => {
                self.ends = Some(BoardPublication::Unconfirmed);
            }
            BoardPushResult::FailedBeforeStart(_) => {}
        }
    }

    /// The answer of a push, or none when the command is killed before it hears one.
    fn pushed_now(&mut self, attempt: &UncertainPush) -> Option<BoardPushResult> {
        let commit = number_of(&attempt.commit_oid);
        let lease = number_of(attempt.fetched_tip.as_ref().expect("an exchange's lease"));
        self.check_lease(lease);
        self.check_handed_on("push");
        self.check_shown("push");
        self.check_goes_on("push");
        let mut world = self.shared.borrow_mut();
        let recorded = &world.stores[self.store].marker;
        if recorded.as_ref() != Some(attempt) {
            let why = format!("#{} pushes {commit} with {recorded:?} on record", self.id);
            world.breaks(Property::PushIsOnRecord, why);
        }
        let uncertain = |undone: Option<Undone>, error: Option<Error>| match undone {
            Some(Undone::UncertainAnswer) => BoardPushResult::Refused {
                message: "simulated".to_owned(),
            },
            _ => BoardPushResult::Uncertain {
                message: "simulated".to_owned(),
                error,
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
                uncertain(undone, None)
            }
            2 => {
                world.note("held-push");
                world.flying.push(flying);
                let timeout = Error::RemoteUnreachable("simulated".to_owned());
                uncertain(undone, Some(timeout))
            }
            3 => {
                world.note("lost-push");
                uncertain(undone, None)
            }
            4 => {
                world.note("killed-in-push");
                world.flying.push(flying);
                world.killed = true;
                return None;
            }
            5 => {
                world.note("damaged-before-push");
                BoardPushResult::FailedBeforeStart(world.damage(self.store))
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
                self.asked = true;
                BoardPushResult::Ok
            }
            _ => BoardPushResult::Rejected,
        })
    }
}

impl Effects for Simulated {
    type WsLock = Lock;
    type State = Log;

    fn observe(&mut self, state: Option<&Log>) {
        self.shown = state.copied();
        self.check_handed_on("showing of a state");
    }

    fn after_unlock(&mut self) {
        self.deferred &= self.holds_ws_lock();
    }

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
        self.begin_round();
        self.git("reuse seed").await?;
        let tip = number_of(seed.tip());
        let cached = self.shared.borrow().stores[self.store].cached == Some(tip);
        Ok(cached.then(|| self.round(TipSource::Seeded, tip)))
    }

    async fn ready_fetch(&mut self) -> Result<(), Error> {
        self.turn("ready fetch").await;
        self.begin_round();
        let damages = self.shared.borrow_mut().fault("damaged-before-fetch", 60);
        if !damages && !self.shared.borrow().stores[self.store].damaged {
            return Ok(());
        }
        let error = self.shared.borrow_mut().damage(self.store);
        Err(self.ended_by(error))
    }

    async fn mark_dirty(&mut self) -> Result<(), Error> {
        self.unmarked = false;
        if let Err(error) = self.write("mark dirty").await {
            self.unmarked = true;
            return Err(self.ended_by(error));
        }
        if !self.undone(Undone::DirtyMark) {
            self.shared.borrow_mut().stores[self.store].dirty = true;
        }
        Ok(())
    }

    async fn fetch(&mut self) -> Result<RoundTip, Error> {
        self.git("fetch").await?;
        self.check_handed_on("fetch");
        if self.shared.borrow_mut().fault("unreachable", 12) {
            let error = Error::RemoteUnreachable("simulated".to_owned());
            return Err(self.ended_by(error));
        }
        let tip = self.shared.borrow().tip();
        self.shared.borrow_mut().show(self.store, tip);
        let Some(mut tip) = tip else {
            let error = Error::ManifestMissing("simulated".to_owned());
            return Err(self.ended_by(error));
        };
        self.shared.borrow_mut().stores[self.store].cached = Some(tip);
        if self.undone(Undone::FetchAfterRejection) && self.rejected.is_some() {
            tip = self.fetched.unwrap_or(tip);
        }
        self.fetched = Some(tip);
        self.asked = true;
        Ok(self.round(TipSource::Fetched, tip))
    }

    /// As `invalidate_after_failed_fetch` does, whose writes pull and rekey share.
    async fn fetch_failed(&mut self, error: Error) -> Error {
        if !self.unmarked && !matches!(error, Error::ManifestMissing(_)) {
            return error;
        }
        let Ok(lock) = self.lock(LockBudget::Cleanup).await else {
            return error;
        };
        if self.write("record no publication").await.is_err() {
            return error;
        }
        let empty = self.shared.borrow().published(&[0; STORES]);
        self.shared.borrow_mut().stores[self.store]
            .meta
            .published_state = Some(empty);
        drop(lock);
        if !self.unmarked && self.write("clear dirty").await.is_ok() {
            self.shared.borrow_mut().stores[self.store].dirty = false;
        }
        error
    }

    async fn reconcile(&mut self, tip: &Oid) -> Result<ReconciledUncertain, Error> {
        self.git("reconcile").await?;
        let world = self.shared.borrow();
        let marker = world.stores[self.store].marker.as_ref();
        Ok(marker.map_or(ReconciledUncertain::None, |marker| {
            world.reconciled(marker, tip)
        }))
    }

    async fn push(&mut self, attempt: &UncertainPush) -> BoardPushResult {
        self.turn("push").await;
        let Some(answer) = self.pushed_now(attempt) else {
            return pending().await;
        };
        self.hear(attempt, &answer);
        answer
    }

    async fn keep_pushed(&mut self, attempt: &UncertainPush) -> Result<(), Error> {
        self.write("keep pushed ref").await?;
        let commit = number_of(&attempt.commit_oid);
        self.shared.borrow_mut().stores[self.store].cached = Some(commit);
        Ok(())
    }

    async fn pause(&mut self, _attempt: u32) -> Result<(), Error> {
        self.turn("pause").await;
        if !self.shared.borrow_mut().fault("cancelled-in-pause", 5) {
            return Ok(());
        }
        Err(self.ended_by(Error::Store(beadroll_store::Error::Cancelled)))
    }

    async fn rebuild(&mut self) -> Result<(), Error> {
        if std::mem::replace(&mut self.rebuilt, true) {
            let why = format!("#{} rebuilds sync.git again", self.id);
            (self.shared.borrow_mut()).breaks(Property::RebuildsAtMostOnce, why);
        }
        if let Err(error) = self.write("rebuild sync.git").await {
            return Err(self.ended_by(error));
        }
        self.shared.borrow_mut().stores[self.store].damaged = false;
        Ok(())
    }

    async fn lock(&mut self, budget: LockBudget) -> Result<Lock, Error> {
        self.turn("take ws.lock").await;
        self.recorded = false;
        if self.shared.borrow_mut().fault("busy-lock", 40) {
            let error = Error::Store(beadroll_store::Error::Timeout);
            return Err(match budget {
                LockBudget::Round => self.ended_by(error),
                LockBudget::Cleanup => error,
            });
        }
        let ws = Rc::clone(&self.shared.borrow().stores[self.store].ws);
        Ok(take(ws, self.id, budget).await)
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

    async fn prune(&mut self, lock: &Lock, listing: &[TreeEntry]) -> Result<(), Error> {
        let (mut meta, binding) = {
            let world = self.shared.borrow();
            (world.stores[self.store].meta.clone(), world.binding.clone())
        };
        let pruning = prune_unlisted(&mut meta, &binding, listing);
        if pruning == Pruning::Unchanged || self.undone(Undone::DigestsBeforePush) {
            return Ok(());
        }
        self.write_under(lock, "prune publication").await?;
        self.shared.borrow_mut().stores[self.store].meta = meta;
        Ok(())
    }

    async fn merge(&mut self, lock: &Lock, round: &RoundTip) -> Result<BoardMergeResult, Error> {
        let theirs = self.shared.borrow().commits[number_of(&round.oid)].log;
        for (replica, theirs) in theirs.into_iter().enumerate() {
            let ours = self.shared.borrow().stores[self.store].log[replica];
            if theirs > ours && !self.undone(Undone::Merge) {
                self.git("read a segment").await?;
                self.write_under(lock, "merge a segment").await?;
                self.shared.borrow_mut().stores[self.store].log[replica] = theirs;
            }
        }
        Ok(BoardMergeResult {
            published_state: self.shared.borrow().published(&theirs),
            remote_lines: BTreeMap::new(),
        })
    }

    async fn record(&mut self, lock: &Lock, published: &PublishedState) -> Result<(), Error> {
        self.write_under(lock, "record publication").await?;
        self.recorded = true;
        if lock.budget == LockBudget::Cleanup || !self.undone(Undone::DigestsBeforePush) {
            let store = &mut self.shared.borrow_mut().stores[self.store];
            store.meta.published_state = Some(published.clone());
        }
        Ok(())
    }

    async fn clear_dirty(&mut self, _lock: &Lock) {
        let dirty = self.shared.borrow().stores[self.store].dirty;
        if dirty && !self.recorded {
            let why = format!("#{} clears it before the record", self.id);
            (self.shared.borrow_mut()).breaks(Property::DirtyUntilRecorded, why);
        }
        if dirty && self.write("clear dirty").await.is_ok() {
            self.shared.borrow_mut().stores[self.store].dirty = false;
        }
    }

    async fn build(&mut self, _lock: &Lock, tip: &Oid) -> Result<BoardBuiltTree, Error> {
        self.git("build tree").await?;
        let mut world = self.shared.borrow_mut();
        let mut log = world.stores[self.store].log;
        let theirs = world.commits[number_of(tip)].log;
        if world.undone == Some(Undone::OthersEvents) {
            log = std::array::from_fn(|at| if at == self.store { log } else { theirs }[at]);
        }
        if log == theirs {
            return Ok(BoardBuiltTree::Unchanged);
        }
        world.trees.push(log);
        Ok(BoardBuiltTree::Changed {
            tree: tree_oid(world.trees.len() - 1),
            digests: digests(&log),
        })
    }

    async fn validate(&mut self, _lock: &Lock) -> Result<Log, Error> {
        self.turn("validate").await;
        self.deferred = true;
        let log = self.shared.borrow().stores[self.store].log;
        if self.shared.borrow_mut().fault("cancelled-validation", 40) {
            let remote = (self.fetched).map(|tip| self.shared.borrow().commits[tip].log);
            if remote == Some(log) {
                self.ends.get_or_insert(BoardPublication::Confirmed);
            }
            return Err(self.ended_by(Error::Store(beadroll_store::Error::Cancelled)));
        }
        if self.shared.borrow_mut().fault("invalid-board", 60) {
            return Err(self.ended_by(Error::Validation("simulated".to_owned())));
        }
        self.validated = Some(log);
        Ok(log)
    }

    async fn commit(
        &mut self,
        _lock: &Lock,
        tip: &Oid,
        tree: &Oid,
        digests: BTreeMap<String, SegmentDigest>,
        merged: &BoardMergeResult,
    ) -> Result<(UncertainPush, i64), Error> {
        self.git("commit").await?;
        let mut world = self.shared.borrow_mut();
        let log = world.trees[number_of(tree)];
        world.commits.push(Commit {
            parent: Some(number_of(tip)),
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
        self.write_under(lock, "write marker").await?;
        let earlier = self.shared.borrow().stores[self.store].marker.is_some();
        let marker = match lock.budget {
            LockBudget::Round if self.undone(Undone::Marker) => return Ok(()),
            LockBudget::Round if earlier && self.undone(Undone::LaterMarker) => return Ok(()),
            LockBudget::Cleanup if self.undone(Undone::PriorMarker) => None,
            _ => Some(push.clone()),
        };
        self.shared.borrow_mut().stores[self.store].marker = marker;
        Ok(())
    }

    async fn clear_marker(&mut self, lock: &Lock) -> Result<(), Error> {
        self.write_under(lock, "clear marker").await?;
        self.shared.borrow_mut().stores[self.store].marker = None;
        Ok(())
    }
}
