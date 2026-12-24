mod checks;
mod faults;

use std::collections::BTreeMap;
use std::future::pending;

use beadroll_git::{Oid, TreeEntry};
use beadroll_store::{PublishedPin, PublishedState, SegmentDigest, UncertainPush};

use super::super::ack::{Pruning, prune_unlisted, standing_against};
use super::super::merge::BoardMergeResult;
use super::super::protocol::{Effects, LockBudget, RoundTip, SeedStanding, TipSource};
use super::super::pull::{BoardPublication, ReconciledUncertain, SeededTip, UncertainResolution};
use super::world::{
    Commit, Lock, Log, Property, STORES, Shared, Store, Undone, commit_oid, digests, listing,
    number_of, tree_oid,
};
use checks::{Due, End};

use crate::board_sync::remote::{BoardBuiltTree, BoardPushResult};
use crate::error::Error;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Task {
    Exchange,
    Pull,
}

/// One command's effects on its store and the remote. Each waits for its turn, which is where
/// the schedule lets other commands run, or kills this one.
pub(super) struct Simulated {
    task: Task,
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
    /// How the earlier push was judged that this round found on record.
    judged: UncertainResolution,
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

impl Simulated {
    pub(super) fn new(shared: Shared, store: usize, id: usize, task: Task) -> Self {
        Self {
            task,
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
            judged: UncertainResolution::None,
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

    fn contradicts_record(&mut self, error: &Error) -> bool {
        matches!(error, Error::ManifestMissing(_))
    }

    fn still_on_record(&self, error: Error) -> Error {
        Error::WithHint {
            source: Box::new(error),
            hint: "the last publication is still on record".to_owned(),
        }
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

    async fn reconcile(&mut self, tip: &Oid) -> Result<ReconciledUncertain, Error> {
        self.git("reconcile").await?;
        let world = self.shared.borrow();
        let marker = world.stores[self.store].marker.as_ref();
        let judged = marker.map_or(ReconciledUncertain::None, |marker| {
            world.reconciled(marker, tip)
        });
        self.judged = judged.summary();
        Ok(judged)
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

    async fn pause(&mut self, attempt: u32) -> Result<(), Error> {
        self.turn("pause").await;
        self.check_rounds(attempt);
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
        self.check_invalidates(budget);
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

    async fn record(&mut self, lock: &Lock, published: PublishedState) -> Result<(), Error> {
        let records = lock.budget == LockBudget::Cleanup || !self.undone(Undone::DigestsBeforePush);
        self.write_under(lock, "record publication", |store| {
            if records {
                store.meta.published_state = Some(published);
            }
        })
        .await?;
        self.recorded = true;
        self.still_dirty = false;
        Ok(())
    }

    async fn record_nothing(&mut self, lock: &Lock) -> Result<(), Error> {
        let empty = self.shared.borrow().published(&[0; STORES]);
        self.write_under(lock, "record no publication", |store| {
            store.meta.published_state = Some(empty);
        })
        .await?;
        self.recorded = true;
        if let Due::Invalidation(error) = self.due.clone() {
            self.due = match self.unmarked {
                true => Due::fails(error),
                false => Due::Unmark(error),
            };
        }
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
        if let Due::Unmark(error) = self.due.clone() {
            self.due = Due::fails(error);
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
        if self.task == Task::Pull {
            self.due = Due::Answer(End::Unchanged);
        } else if self.unchanged {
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
        _remote_lines: &BTreeMap<String, usize>,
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
                pin: PublishedPin::from_binding(&world.binding),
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
