mod checks;

use std::collections::BTreeMap;
use std::future::{pending, poll_fn};
use std::rc::Rc;
use std::task::Poll;

use beadroll_git::{Oid, TreeEntry};
use beadroll_store::{PublishedState, SegmentDigest, UncertainPush};

use super::super::ack::{Pruning, prune_unlisted, standing_against};
use super::super::merge::BoardMergeResult;
use super::super::protocol::{Effects, LockBudget, RoundTip, SeedStanding, TipSource};
use super::super::pull::{BoardPublication, ReconciledUncertain, SeededTip};
use super::world::{
    Commit, Flying, Lock, Log, Property, STORES, Shared, Store, Undone, commit_oid, digests,
    listing, number_of, take, tree_oid,
};
use checks::{Due, End};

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
    /// What failed while cleaning up, until the exchange warns of it.
    unwarned: Option<Error>,
    rejected: Option<(usize, usize)>,
    rejections: u32,
    /// The push whose answer left it open whether it lands.
    uncertain: Option<Oid>,
    due: Due,
    rebuilt: bool,
    /// Whether the publication has been recorded since ws.lock was taken.
    recorded: bool,
    fetched: Option<usize>,
    /// Whether this round has built a tree that the remote already has.
    unchanged: bool,
    unmarked: bool,
    /// Whether the remote has been asked, by a fetch or an accepted push.
    asked: bool,
    /// Of the last wait for ws.lock.
    budget: LockBudget,
    /// The markers on disk when something failed that would have replaced them.
    stuck: Vec<Oid>,
    /// Whether a clean-up of this round failed before it recorded the publication.
    unrecorded: bool,
    /// Whether clearing the dirty mark has failed since the publication was recorded.
    still_dirty: bool,
    /// Whether validation still holds what it defers until ws.lock is released.
    deferred: bool,
    /// What this round has validated, and what the observer was shown last.
    validated: Option<Log>,
    shown: Option<Log>,
}

fn failed(effect: &str) -> Error {
    Error::Store(beadroll_store::Error::io_message(format!(
        "failed to {effect}"
    )))
}

impl Simulated {
    pub(super) fn new(shared: Shared, store: usize, id: usize) -> Self {
        Self {
            shared,
            store,
            id,
            attempts: Vec::new(),
            pushed: Vec::new(),
            unwarned: None,
            rejected: None,
            rejections: 0,
            uncertain: None,
            due: Due::Round,
            rebuilt: false,
            recorded: false,
            fetched: None,
            unchanged: false,
            unmarked: false,
            asked: false,
            budget: LockBudget::Round,
            stuck: Vec::new(),
            unrecorded: false,
            still_dirty: false,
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

    /// Fails before it takes effect, or after, when a rename or a removal cannot be flushed.
    async fn write(&self, effect: &str, apply: impl FnOnce(&mut Store)) -> Result<(), Error> {
        self.turn(effect).await;
        let mut world = self.shared.borrow_mut();
        if world.fault("failed-write", 80) {
            return Err(failed(effect));
        }
        apply(&mut world.stores[self.store]);
        match world.fault("failed-flush", 120) {
            true => Err(failed(effect)),
            false => Ok(()),
        }
    }

    async fn write_under(
        &mut self,
        lock: &Lock,
        effect: &str,
        apply: impl FnOnce(&mut Store),
    ) -> Result<(), Error> {
        let written = self.write(effect, apply).await;
        written.map_err(|error| self.failed_under(lock.budget, error))
    }

    async fn read(&self, effect: &str) -> Result<(), Error> {
        self.turn(effect).await;
        match self.shared.borrow_mut().fault("failed-read", 200) {
            true => Err(failed(effect)),
            false => Ok(()),
        }
    }

    async fn try_lock(&mut self, budget: LockBudget) -> Result<Lock, Error> {
        self.turn("take ws.lock").await;
        self.recorded = false;
        self.budget = budget;
        if self.shared.borrow_mut().fault("busy-lock", 40) {
            return Err(Error::Store(beadroll_store::Error::Timeout));
        }
        let ws = Rc::clone(&self.shared.borrow().stores[self.store].ws);
        Ok(take(ws, self.id, budget).await)
    }

    /// Reads or writes `sync.git`, which may turn out to be damaged.
    async fn git(&mut self, effect: &str) -> Result<(), Error> {
        self.turn(effect).await;
        let mut world = self.shared.borrow_mut();
        let error = if world.fault("damaged-in-place", 150) {
            world.damage(self.store)
        } else if world.fault("failed-git", 300) {
            failed(effect)
        } else {
            return Ok(());
        };
        drop(world);
        Err(self.ended_by(error))
    }

    /// Drops the digests of the last publication, as the store does within `fetch_failed`.
    async fn invalidate(&mut self) -> Result<(), Error> {
        let _lock = self.try_lock(LockBudget::Cleanup).await?;
        let empty = self.shared.borrow().published(&[0; STORES]);
        self.write("record no publication", |store| {
            store.meta.published_state = Some(empty);
        })
        .await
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

    /// The answer of a push, or none when the command is killed before it hears one.
    fn pushed_now(&mut self, attempt: &UncertainPush) -> Option<BoardPushResult> {
        let commit = number_of(&attempt.commit_oid);
        let lease = number_of(attempt.fetched_tip.as_ref().expect("an exchange's lease"));
        self.check_lease(lease);
        self.check_handed_on("push");
        self.check_shown("push");
        self.check_due(&Due::Push);
        let mut world = self.shared.borrow_mut();
        if self.fetched == Some(lease) {
            self.check_recorded(&mut world, lease, "push");
        }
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
            false if world.rejects_all => 7,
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
            5 if world.tape.below(2) == 0 => {
                world.note("damaged-before-push");
                BoardPushResult::FailedBeforeStart(world.damage(self.store))
            }
            5 => {
                world.note("never-started");
                BoardPushResult::FailedBeforeStart(failed("start the push"))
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
        self.check_warning(&message);
        self.shared
            .borrow_mut()
            .say(format!("    warns: {message}"));
    }

    async fn marker(&mut self) -> Result<Option<UncertainPush>, Error> {
        if let Err(error) = self.read("read marker").await {
            return Err(match self.holds_ws_lock() {
                true => self.failed_under(self.budget, error),
                false => error,
            });
        }
        Ok(self.shared.borrow().stores[self.store].marker.clone())
    }

    async fn reuse(&mut self, seed: SeededTip) -> Result<Option<RoundTip>, Error> {
        self.begin_round();
        self.check_judged_afresh();
        self.git("reuse seed").await?;
        let tip = number_of(seed.tip());
        let cached = self.shared.borrow().stores[self.store].cached == Some(tip);
        if !cached {
            self.due = Due::Round;
            return Ok(None);
        }
        Ok(Some(self.round(TipSource::Seeded, tip)))
    }

    async fn ready_fetch(&mut self) -> Result<(), Error> {
        self.turn("ready fetch").await;
        self.begin_round();
        let damages = self.shared.borrow_mut().fault("damaged-before-fetch", 60);
        if !damages && !self.shared.borrow().stores[self.store].damaged {
            return Ok(());
        }
        let error = self.shared.borrow_mut().damage(self.store);
        Err(self.fetch_fails(error))
    }

    async fn mark_dirty(&mut self) -> Result<(), Error> {
        self.unmarked = false;
        let marks = !self.undone(Undone::DirtyMark);
        let marked = self.write("mark dirty", |store| store.dirty |= marks).await;
        marked.map_err(|error| {
            self.unmarked = true;
            self.fetch_fails(error)
        })
    }

    async fn fetch(&mut self) -> Result<RoundTip, Error> {
        let started = self.git("fetch").await;
        started.map_err(|error| self.fetch_fails(error))?;
        self.check_handed_on("fetch");
        if self.shared.borrow_mut().fault("unreachable", 12) {
            let error = Error::RemoteUnreachable("simulated".to_owned());
            return Err(self.fetch_fails(error));
        }
        let tip = self.shared.borrow().tip();
        self.shared.borrow_mut().show(self.store, tip);
        let Some(mut tip) = tip else {
            let error = Error::ManifestMissing("simulated".to_owned());
            return Err(self.fetch_fails(error));
        };
        self.shared.borrow_mut().stores[self.store].cached = Some(tip);
        let listed = self.git("list the tip").await;
        listed.map_err(|error| self.fetch_fails(error))?;
        if self.undone(Undone::FetchAfterRejection) && self.rejected.is_some() {
            tip = self.fetched.unwrap_or(tip);
        }
        self.fetched = Some(tip);
        self.asked = true;
        Ok(self.round(TipSource::Fetched, tip))
    }

    /// As `invalidate_after_failed_fetch` does, whose writes pull and rekey share.
    async fn fetch_failed(&mut self, error: Error) -> Error {
        self.check_due(&Due::Invalidation(error.clone()));
        if !self.unmarked && !matches!(error, Error::ManifestMissing(_)) {
            return self.ended_by(error);
        }
        let invalidated = self.invalidate().await.is_ok();
        if invalidated && !self.unmarked {
            let _ = self.write("clear dirty", |store| store.dirty = false).await;
        }
        if invalidated || !self.unmarked {
            return self.ended_by(error);
        }
        self.ended_by(Error::WithHint {
            source: Box::new(error),
            hint: "the last publication is still on record".to_owned(),
        })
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
        let commit = number_of(&attempt.commit_oid);
        let added = self.shared.borrow().added(commit);
        self.check_due(&Due::Keep(added));
        self.due = Due::Answer(End::Pushed(added));
        let keep = |store: &mut Store| store.cached = Some(commit);
        let kept = self.write("keep pushed ref", keep).await;
        kept.map_err(|error| self.owes_warning(error))
    }

    async fn pause(&mut self, _attempt: u32) -> Result<(), Error> {
        self.turn("pause").await;
        let last = self.due == Due::Answer(End::Contended);
        if !last {
            self.check_due(&Due::Pause);
        }
        if !self.shared.borrow_mut().fault("cancelled-in-pause", 5) {
            if !last {
                self.due = Due::Round;
            }
            return Ok(());
        }
        Err(self.ended_by(Error::Store(beadroll_store::Error::Cancelled)))
    }

    async fn rebuild(&mut self) -> Result<(), Error> {
        self.check_due(&Due::Rebuild);
        self.rebuilt = true;
        let replace = |store: &mut Store| store.damaged = false;
        if let Err(error) = self.write("rebuild sync.git", replace).await {
            return Err(self.ended_by(error));
        }
        self.due = Due::Round;
        Ok(())
    }

    async fn lock(&mut self, budget: LockBudget) -> Result<Lock, Error> {
        let taken = self.try_lock(budget).await;
        taken.map_err(|error| self.failed_under(budget, error))
    }

    async fn seed_standing(
        &mut self,
        lock: &Lock,
        listing: &[TreeEntry],
    ) -> Result<SeedStanding, Error> {
        let read = self.read("weigh seed").await;
        read.map_err(|error| self.failed_under(lock.budget, error))?;
        let world = self.shared.borrow();
        let store = &world.stores[self.store];
        let standing = match store.dirty {
            true => SeedStanding::Contradicted,
            false => standing_against(&store.meta, &world.binding, listing),
        };
        if standing == SeedStanding::Contradicted {
            self.due = Due::Round;
        }
        Ok(standing)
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
        self.write_under(lock, "prune publication", |store| store.meta = meta)
            .await
    }

    async fn merge(&mut self, lock: &Lock, round: &RoundTip) -> Result<BoardMergeResult, Error> {
        let theirs = self.shared.borrow().commits[number_of(&round.oid)].log;
        for (replica, theirs) in theirs.into_iter().enumerate() {
            let ours = self.shared.borrow().stores[self.store].log[replica];
            if theirs > ours && !self.undone(Undone::Merge) {
                self.git("read a segment").await?;
                let merge = |store: &mut Store| store.log[replica] = theirs;
                self.write_under(lock, "merge a segment", merge).await?;
            }
        }
        Ok(BoardMergeResult {
            published_state: self.shared.borrow().published(&theirs),
            remote_lines: BTreeMap::new(),
        })
    }

    async fn record(&mut self, lock: &Lock, published: &PublishedState) -> Result<(), Error> {
        let records = lock.budget == LockBudget::Cleanup || !self.undone(Undone::DigestsBeforePush);
        self.write_under(lock, "record publication", |store| {
            if records {
                store.meta.published_state = Some(published.clone());
            }
        })
        .await?;
        self.recorded = true;
        self.still_dirty = false;
        Ok(())
    }

    async fn clear_dirty(&mut self, _lock: &Lock) {
        let dirty = self.shared.borrow().stores[self.store].dirty;
        if dirty && !self.recorded {
            let why = format!("#{} clears it before the record", self.id);
            (self.shared.borrow_mut()).breaks(Property::DirtyUntilRecorded, why);
        }
        let clear = |store: &mut Store| store.dirty = false;
        self.still_dirty = dirty && self.write("clear dirty", clear).await.is_err();
    }

    async fn build(&mut self, _lock: &Lock, tip: &Oid) -> Result<BoardBuiltTree, Error> {
        self.git("build tree").await?;
        let mut world = self.shared.borrow_mut();
        let mut log = world.stores[self.store].log;
        let theirs = world.commits[number_of(tip)].log;
        if world.undone == Some(Undone::OthersEvents) {
            log = std::array::from_fn(|at| if at == self.store { log } else { theirs }[at]);
        }
        self.unchanged = log == theirs;
        if self.unchanged {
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
        let fetched = self.fetched.is_some();
        if self.shared.borrow_mut().fault("cancelled-validation", 40) {
            let error = Error::Store(beadroll_store::Error::Cancelled);
            if self.unchanged && fetched {
                let failed = End::Failed(error.clone(), BoardPublication::Confirmed);
                self.due = Due::Answer(failed);
            }
            return Err(self.ended_by(error));
        }
        if self.shared.borrow_mut().fault("invalid-board", 60) {
            return Err(self.ended_by(Error::Validation("simulated".to_owned())));
        }
        if self.unchanged {
            // A seed may be out of date, so only a fetch confirms that nothing is left to push.
            self.due = match fetched {
                true => Due::Answer(End::Unchanged),
                false => Due::Round,
            };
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
        Ok((attempt, world.added(world.commits.len() - 1)))
    }

    async fn write_marker(&mut self, lock: &Lock, push: &UncertainPush) -> Result<(), Error> {
        let earlier = self.shared.borrow().stores[self.store].marker.clone();
        let marker = match lock.budget {
            LockBudget::Round if self.undone(Undone::Marker) => earlier,
            LockBudget::Round if earlier.is_some() && self.undone(Undone::LaterMarker) => earlier,
            LockBudget::Cleanup if self.undone(Undone::PriorMarker) => None,
            _ => Some(push.clone()),
        };
        self.write_under(lock, "write marker", |store| store.marker = marker)
            .await
    }

    async fn clear_marker(&mut self, lock: &Lock) -> Result<(), Error> {
        self.write_under(lock, "clear marker", |store| store.marker = None)
            .await
    }
}
