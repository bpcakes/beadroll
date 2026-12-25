mod checks;
mod faults;
mod steps;

use std::collections::BTreeSet;

use beadroll_core::id::EventId;
use beadroll_core::json::Object;
use beadroll_git::{Oid, PushOutcome};

use super::super::protocol::{Effects, ReadRetry, Settlement, Stopped};
use super::world::{ACTORS, Attempt, Lock, Property, Request, Shared, Tree, Undone, Verb, World};
use crate::error::Error;
use crate::link::{PublishFailure, PublishMode};
use crate::receipts::{Acceptance, Judged, Order, SignatureMatch, depends_on_order, judge};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Answer {
    AlreadySo,
    Commented,
    Changed(EventId),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Refusal {
    NoTracker,
    HeldBy(usize),
    NotOwner,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Change {
    Nothing,
    Comment,
    Ownership(EventId),
}

pub(super) struct Merged {
    theirs: Tree,
    /// Pending attempts that the remote turned out to have accepted.
    accepted: Vec<EventId>,
}

pub(super) struct Retry {
    accepted: EventId,
    obsolete: Vec<EventId>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Push {
    mode: PublishMode,
    outcome: PushOutcome,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Beside {
    Nothing,
    Pending,
    /// Both pending attempts and writes that were never published.
    Unpublished,
}

/// One command's effects on its store and the remote. Each waits for its turn, which is where
/// the schedule lets other commands run, or kills this one.
pub(super) struct Simulated {
    shared: Shared,
    actor: usize,
    store: usize,
    id: usize,
    request: Request,
    /// The tip that this round fetched.
    fetched: Option<Option<usize>>,
    /// The latest version that the remote is known to have had.
    learned: Option<usize>,
    made: Vec<EventId>,
    /// Attempts on record as accepted, or known to never land.
    settled: Vec<EventId>,
    /// Whether a file that should go could not be removed.
    stuck: bool,
    commented: bool,
    rounds: u32,
    rebuilt: bool,
    pushed: Option<Push>,
    /// The error that the protocol was last given and may not swallow.
    failed: Option<Error>,
    /// How many versions had been sent by the time of that fetch, by anyone.
    sent_before: usize,
    /// What there was in the store when it made sure that its answer stands.
    beside: Beside,
    /// Whether what was published could not be noted.
    unnoted: bool,
}

impl Simulated {
    pub(super) fn new(shared: Shared, actor: usize, id: usize, request: Request) -> Self {
        Self {
            shared,
            actor,
            store: ACTORS[actor],
            id,
            request,
            fetched: None,
            learned: None,
            made: Vec::new(),
            settled: Vec::new(),
            stuck: false,
            commented: false,
            rounds: 0,
            rebuilt: false,
            pushed: None,
            failed: None,
            sent_before: 0,
            beside: Beside::Nothing,
            unnoted: false,
        }
    }

    fn undone(&self, undone: Undone) -> bool {
        self.shared.borrow().undone == Some(undone)
    }

    fn change(&self, world: &mut World) -> Result<(Answer, Change), Refusal> {
        let mut tree = world.stores[self.store].tree.clone();
        let mut untold = world.unanswered[self.actor].iter().rev();
        let untold = untold.find(|id| tree.attempts.contains(id)).copied();
        let unread = untold.filter(|_| world.overlooks || world.fault("unread-attempt", 4));
        tree.attempts.retain(|id| Some(*id) != unread);
        if tree.journals[0] == 0 {
            return Err(Refusal::NoTracker);
        }
        let held = world.claim_in(&tree);
        let (op, data): (&str, Object) = match (self.request.verb, held) {
            (Verb::Comment, _) => return Ok((Answer::Commented, Change::Comment)),
            (Verb::Claim | Verb::Takeover, Some((_, owner))) if owner == self.actor => {
                return Ok((Answer::AlreadySo, Change::Nothing));
            }
            (Verb::Claim, Some((_, owner))) => return Err(Refusal::HeldBy(owner)),
            (Verb::Claim | Verb::Takeover, held) => {
                let over = held.map(|(claim, _)| claim);
                ("claim", world.claim_payload(&tree, over))
            }
            (Verb::Release, Some((claim, owner))) if owner == self.actor => {
                ("release", World::release_payload(claim))
            }
            (Verb::Release, _) => return Err(Refusal::NotOwner),
        };
        let (id, event) = world.event(self.actor, &tree, op, data);
        let attempt = Attempt {
            made: world.attempts.len(),
            event,
            actor: self.actor,
            request: self.request,
            unread: unread.is_some(),
        };
        world.attempts.insert(id, attempt);
        Ok((Answer::Changed(id), Change::Ownership(id)))
    }
}

fn made(change: &Change) -> EventId {
    match change {
        Change::Ownership(attempt) => *attempt,
        Change::Nothing | Change::Comment => panic!("only a change of ownership is attempted"),
    }
}

impl Effects for Simulated {
    type Lock = Lock;
    type Merged<'l> = Merged;
    type Change<'l> = Change;
    type Swept = Vec<EventId>;
    type Answer = Answer;
    type Refusal = Refusal;
    type Attempt = EventId;
    type Events = EventId;
    type Receipts = Vec<EventId>;
    type Retry = Retry;
    type Accepted = EventId;

    fn is_accepted(&self, attempt: &EventId) -> bool {
        let world = self.shared.borrow();
        world.stores[self.store].tree.attempts.contains(attempt)
    }

    fn is_empty(&self, swept: &Vec<EventId>) -> bool {
        swept.is_empty()
    }

    fn changes_ownership(&self, change: &Self::Change<'_>) -> bool {
        matches!(change, Change::Ownership(_))
    }

    fn refused(&self) -> Error {
        Error::RemoteRefused("the fence".to_owned())
    }

    fn refused_attempt(&self) -> Error {
        Error::RemoteRefused("the attempt".to_owned())
    }

    fn refused_standing(&self) -> Error {
        Error::RemoteRefused("the standing fence".to_owned())
    }

    fn unresolved(&self) -> Error {
        Error::Unresolved("simulated".to_owned())
    }

    fn unresolved_standing(&self) -> Error {
        Error::Unresolved("simulated standing".to_owned())
    }

    fn contended(&self) -> Error {
        Error::SyncConflict("simulated".to_owned())
    }

    async fn lock(&mut self) -> Result<Lock, Error> {
        self.locked().await
    }

    async fn fetch(&mut self, _lock: &Lock) -> Result<Option<Oid>, Error> {
        self.rounds += 1;
        self.check_rounds();
        self.failed = None;
        Ok(self.fetch_tip().await?.map(faults::commit_oid))
    }

    async fn merge<'l>(
        &mut self,
        _lock: &'l Lock,
        tip: Option<&Oid>,
    ) -> Result<Self::Merged<'l>, Error> {
        self.merge_tip(tip.map(faults::number_of)).await
    }

    async fn settle_receipts(
        &mut self,
        _lock: &Lock,
        merged: &Self::Merged<'_>,
    ) -> Result<Settlement<Self>, Error> {
        self.read("read receipts").await?;
        let mut world = self.shared.borrow_mut();
        let store = &world.stores[self.store];
        let mut readable = store.tree.clone();
        let settled = store.receipts.iter().filter(|receipt| {
            let unsettled = store.pending.contains(receipt) && !merged.accepted.contains(receipt);
            world.attempts[receipt].actor == self.actor && !unsettled
        });
        let settled = settled.map(|receipt| {
            let matched = match world.attempts[receipt].request == self.request {
                true => SignatureMatch::Matches,
                false => SignatureMatch::Other,
            };
            let acceptance = match store.tree.attempts.contains(receipt) {
                true => Acceptance::Accepted,
                false => Acceptance::Unaccepted,
            };
            (*receipt, matched, acceptance)
        });
        let mut settled: Vec<(EventId, SignatureMatch, Acceptance)> = settled.collect();
        // Whether anything happened that may leave their order unknown.
        let mut excused = false;
        if depends_on_order(&settled) {
            let on_record = settled
                .iter()
                .filter(|found| found.2 == Acceptance::Accepted);
            let accepted: BTreeSet<EventId> = on_record.map(|found| found.0).collect();
            let garbled = world.fault("garbled-attempt", 4);
            if garbled {
                let which = world.tape.below(readable.attempts.len());
                let which = readable.attempts.iter().nth(which).copied();
                readable.attempts.retain(|attempt| Some(*attempt) != which);
            }
            excused = garbled || accepted.iter().any(|id| world.attempts[id].unread);
            let order = Order::of(world.journal(&readable).settled_view(), &accepted);
            for (receipt, _, acceptance) in &mut settled {
                if accepted.contains(receipt) {
                    *acceptance = order.acceptance(*receipt);
                }
            }
        }
        let judged = judge(settled);
        let overlook_retry = world.undone == Some(Undone::Recognize);
        drop(world);
        let judged = match judged {
            Judged::Recognized { accepted, obsolete } if overlook_retry => Judged::New {
                obsolete,
                superseded: vec![accepted],
            },
            judged => judged,
        };
        match judged {
            Judged::Recognized { accepted, obsolete } => {
                Ok(Settlement::Accepted(Retry { accepted, obsolete }))
            }
            Judged::New {
                obsolete,
                superseded,
            } => Ok(Settlement::New {
                obsolete,
                superseded,
            }),
            Judged::Unordered => {
                let error = Error::InvalidAcceptedAttempt("simulated".to_owned());
                Err(match excused {
                    true => self.gives(error),
                    false => error,
                })
            }
        }
    }

    async fn drop_accepted_pending(
        &mut self,
        _lock: &Lock,
        merged: &Self::Merged<'_>,
    ) -> Result<(), Error> {
        self.drop_accepted(merged).await
    }

    async fn retire(&mut self, _lock: &Lock, receipts: Vec<EventId>) -> Result<(), Error> {
        for receipt in receipts {
            self.remove("retire a receipt", |store| {
                store.receipts.remove(&receipt);
            })
            .await?;
        }
        Ok(())
    }

    async fn sweep(&mut self, _lock: &Lock) -> Result<Vec<EventId>, Error> {
        self.pending_attempts().await
    }

    async fn has_pending(&mut self, _lock: &Lock) -> Result<bool, Error> {
        Ok(!self.pending_attempts().await?.is_empty())
    }

    async fn fence_off(&mut self, _lock: &Lock, tip: &Oid) -> Result<PushOutcome, Error> {
        self.check_lease(Some(tip));
        let published = {
            let world = self.shared.borrow();
            let published = world.tree_at(self.fetched.flatten());
            self.beside = match published.holds(&world.stores[self.store].tree) {
                true => Beside::Pending,
                false => Beside::Unpublished,
            };
            published
        };
        Ok(self.fence_with(published).await?)
    }

    async fn fence(
        &mut self,
        _lock: &Lock,
        tip: Option<&Oid>,
        _merged: &Self::Merged<'_>,
    ) -> Result<PushOutcome, Error> {
        self.check_lease(tip);
        let ours = self.shared.borrow().stores[self.store].tree.clone();
        Ok(self.fence_with(ours).await?)
    }

    async fn drop_swept(&mut self, _lock: &Lock, swept: Vec<EventId>) -> Result<(), Error> {
        for attempt in swept {
            self.give_up(attempt).await?;
        }
        Ok(())
    }

    async fn decide<'l>(
        &mut self,
        _lock: &'l Lock,
        merged: Self::Merged<'l>,
    ) -> Result<(Answer, Self::Change<'l>), Stopped<Refusal>> {
        self.read("decide").await?;
        self.check_settled(&merged.theirs);
        let decided = self.change(&mut self.shared.borrow_mut());
        let line = format!("    decides: {decided:?}");
        self.shared.borrow_mut().say(line);
        decided.map_err(Stopped::Declined)
    }

    async fn append(&mut self, _lock: &Lock, change: &mut Self::Change<'_>) -> Result<(), Error> {
        let actor = self.actor;
        match change {
            Change::Ownership(_) => return Ok(()),
            Change::Nothing => {
                let mut world = self.shared.borrow_mut();
                let published = world.tree_at(world.tip).attempts;
                if self.owed(&world, &published).is_none() {
                    world.goes_on(actor);
                }
                return Ok(());
            }
            Change::Comment => {}
        }
        let data = Object::from_iter([("text".into(), "simulated".into())]);
        let store = self.store;
        let tree = self.shared.borrow().stores[store].tree.clone();
        let (_, event) = (self.shared.borrow_mut()).event(actor, &tree, "comment", data);
        self.turn("append a comment").await;
        if self.shared.borrow_mut().fault("failed-write", 80) {
            return Err(self.fails("append a comment"));
        }
        let mut world = self.shared.borrow_mut();
        world.journals[store].push(event);
        world.stores[store].tree.journals[store] += 1;
        world.goes_on(actor);
        self.commented = true;
        Ok(())
    }

    async fn prepare(&mut self, _lock: &Lock, change: &Self::Change<'_>) -> Result<EventId, Error> {
        let attempt = made(change);
        let (receipt, pending) = (!self.undone(Undone::Receipt), !self.undone(Undone::Pending));
        let actor = self.actor;
        self.made.push(attempt);
        self.shared.borrow_mut().unanswered[actor].push(attempt);
        self.write("write a receipt", |store| {
            if receipt {
                store.receipts.insert(attempt);
            }
        })
        .await?;
        self.write("write a pending attempt", |store| {
            if pending {
                store.pending.insert(attempt);
            }
        })
        .await?;
        Ok(attempt)
    }

    async fn publish(
        &mut self,
        _lock: &Lock,
        tip: Option<&Oid>,
        change: &Self::Change<'_>,
    ) -> Result<PushOutcome, PublishFailure> {
        self.check_lease(tip);
        self.push(Some(made(change)), PublishMode::IfChanged).await
    }

    async fn drop_unlanded(&mut self, _lock: &Lock, attempt: EventId) -> Result<(), Error> {
        self.give_up(attempt).await
    }

    async fn confirm(&mut self, _lock: &Lock, change: &Self::Change<'_>) -> Result<(), Error> {
        let attempt = made(change);
        self.write("record what was accepted", |store| {
            store.tree.attempts.insert(attempt);
        })
        .await?;
        self.settled.push(attempt);
        Ok(())
    }

    fn events(&self, change: &Self::Change<'_>, _attempt: &EventId) -> Result<EventId, Error> {
        Ok(made(change))
    }

    async fn remove_pending(&mut self, _lock: &Lock, attempt: &EventId) -> Result<(), Error> {
        self.remove("remove a pending attempt", |store| {
            store.pending.remove(attempt);
        })
        .await
    }

    async fn note_fetched(&mut self, _lock: &Lock) {
        self.turn("note what was fetched").await;
        let fetched = self.shared.borrow().tree_at(self.fetched.flatten());
        self.notes(&fetched);
    }

    async fn note_accepted(&mut self, _lock: &Lock, merged: &Self::Merged<'_>) {
        self.turn("note what was accepted").await;
        self.notes(&merged.theirs);
    }

    async fn note_published(&mut self, _lock: &Lock) {
        let earlier = self.failed.take();
        self.unnoted = self.read("note what was published").await.is_err();
        self.failed = earlier;
        if !self.unnoted {
            let ours = self.shared.borrow().stores[self.store].tree.clone();
            self.notes(&ours);
        }
    }

    async fn read_accepted(&mut self, attempt: &EventId) -> Result<EventId, Error> {
        self.check_unlocked("read an accepted attempt");
        self.read("read an accepted attempt").await?;
        Ok(*attempt)
    }

    async fn read_retry(&mut self, retry: Retry) -> Result<ReadRetry<Self>, Error> {
        self.check_unlocked("read a recognized attempt");
        self.read("read a recognized attempt").await?;
        let Retry { accepted, obsolete } = retry;
        Ok(ReadRetry { accepted, obsolete })
    }

    async fn rebuild(&mut self, _lock: &Lock) -> Result<(), Error> {
        if std::mem::replace(&mut self.rebuilt, true) {
            let why = format!("#{} rebuilds again", self.id);
            self.shared.borrow_mut().breaks(Property::RebuildsOnce, why);
        }
        self.write("rebuild sync.git", |store| store.damaged = false)
            .await
    }

    async fn pause(&mut self, round: u32) -> Result<(), Error> {
        self.check_unlocked("pause");
        self.check_pause(round);
        self.turn("pause").await;
        if self.shared.borrow_mut().fault("cancelled-in-pause", 40) {
            return Err(self.gives(faults::cancelled()));
        }
        Ok(())
    }
}
