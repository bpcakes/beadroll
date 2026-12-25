use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::future::poll_fn;
use std::rc::Rc;
use std::task::Poll;

use beadroll_core::id::{EventId, ReplicaId};
use beadroll_core::journal::{Journal, JournalOrder};
use beadroll_core::json::{Fields, Object, Value};
use beadroll_core::projection::{Projection, project};
use beadroll_test_support::events::{Event, claim_data, creation, ordered_id};
use beadroll_test_support::json;

use crate::error::Error;
use crate::testing::tape::Tape;

pub(super) const MACHINES: usize = 3;

/// Where ids start, with room for earlier ones.
const NOON: u64 = 1_000_000;

/// The machine of each actor. Two of them share a store and its lock.
pub(super) const ACTORS: [usize; 4] = [0, 0, 1, 2];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Property {
    AcceptedTakesEffect,
    AcceptedStays,
    AcceptedOnce,
    AcceptedIsNotGivenUp,
    GivenUpNeverLands,
    PushIsOnRecord,
    DecidesOnceSettled,
    PublishesOnWhatItFetched,
    PublishesATracker,
    AnswersWithWhatWasAccepted,
    AnswersOnceNothingCanLand,
    AnswersWithWhatFailed,
    StopsWhenItFails,
    CommentIsWritten,
    RepeatPublishesNothing,
    AnsweredLeavesNoFiles,
    LeavesOnlyWhatMayLand,
    UnansweredIsOnRecord,
    NotesOnlyWhatIsPublished,
    NotesWhatItLearned,
    WaitsWithoutTheLock,
    RebuildsOnce,
    RoundsAreCounted,
    CommandsFinish,
    StoresConverge,
}

impl Property {
    /// Whether it is a means to the others. An undone protection has to show its harm instead.
    fn is_means(self) -> bool {
        matches!(
            self,
            Self::PushIsOnRecord
                | Self::DecidesOnceSettled
                | Self::UnansweredIsOnRecord
                | Self::RepeatPublishesNothing
        )
    }
}

/// An effect that does not do what the protocol relies on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Undone {
    Fence,
    /// The fence then publishes nothing when it finds nothing to add.
    FenceWithoutChange,
    UncertainAnswer,
    Pending,
    Receipt,
    /// A repeated command is taken for a new one instead of being recognized.
    Recognize,
    /// A store then decides, and publishes, without what others have done.
    Merge,
    /// The remote then takes a push that was not made on its tip.
    Lease,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Verb {
    Claim,
    Takeover,
    Release,
    /// Changes no ownership, so it needs no answer from the remote.
    Comment,
}

/// How a command was asked for. Two may do the same and still not be the same command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Wording {
    ByName,
    Otherwise,
}

/// What tells a repeated command from another one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Request {
    pub(super) verb: Verb,
    pub(super) wording: Wording,
}

pub(super) struct Attempt {
    /// Its place among all attempts. Its id does not tell, since a clock may go back.
    pub(super) made: usize,
    pub(super) event: Value,
    pub(super) actor: usize,
    pub(super) request: Request,
    /// Whether its command could not read all that its store held.
    pub(super) unread: bool,
}

/// What a store holds, or a published version: of each machine's journal the first so many
/// events, and accepted attempts.
#[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Tree {
    pub(super) journals: [usize; MACHINES],
    pub(super) attempts: BTreeSet<EventId>,
}

impl Tree {
    pub(super) fn holds(&self, other: &Self) -> bool {
        let journals = self.journals.iter().zip(&other.journals);
        journals.into_iter().all(|(has, needs)| has >= needs)
            && self.attempts.is_superset(&other.attempts)
    }

    pub(super) fn add(&mut self, other: &Self) {
        for (has, more) in self.journals.iter_mut().zip(other.journals) {
            *has = (*has).max(more);
        }
        self.attempts.extend(&other.attempts);
    }
}

pub(super) struct Commit {
    pub(super) parent: Option<usize>,
    pub(super) tree: Tree,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Pushes {
    Judged,
    /// Accepted, but the reply is lost.
    Unheard,
    Rejected,
    Held,
}

pub(super) struct Flying {
    pub(super) commit: usize,
    pub(super) store: usize,
    pub(super) attempt: Option<EventId>,
}

#[derive(Default)]
pub(super) struct Store {
    pub(super) tree: Tree,
    pub(super) pending: BTreeSet<EventId>,
    pub(super) receipts: BTreeSet<EventId>,
    /// What the store has noted as published.
    pub(super) noted: Tree,
    /// Damage to `sync.git` lasts until a command rebuilds it.
    pub(super) damaged: bool,
    pub(super) lock: Holder,
}

/// The command that holds a lock.
pub(super) type Holder = Rc<Cell<Option<usize>>>;

pub(super) struct Lock {
    held: Holder,
}

impl Drop for Lock {
    fn drop(&mut self) {
        self.held.set(None);
    }
}

pub(super) async fn take(held: Holder, id: usize) -> Lock {
    poll_fn(|_| match held.get() {
        Some(_) => Poll::Pending,
        None => {
            held.set(Some(id));
            Poll::Ready(())
        }
    })
    .await;
    Lock { held }
}

pub(super) struct World {
    pub(super) tape: Tape,
    pub(super) issue: EventId,
    /// All that was ever written to each machine's journal, and every attempt ever made.
    pub(super) journals: [Vec<Value>; MACHINES],
    pub(super) attempts: BTreeMap<EventId, Attempt>,
    minted: u64,
    replayed: BTreeMap<Tree, Rc<Projection>>,
    pub(super) commits: Vec<Commit>,
    /// The published version. The remote never goes back from one.
    pub(super) tip: Option<usize>,
    pub(super) flying: Vec<Flying>,
    pub(super) stores: [Store; MACHINES],
    /// The attempts of each actor that it is owed an answer about, whatever became of their files.
    /// A debt ends with the answer, with a later command of the actor that succeeds, or once the
    /// attempt can never land.
    /// In the order in which they were made.
    pub(super) unanswered: [Vec<EventId>; ACTORS.len()],
    /// Those before a later command that succeeded. Their receipts may be there still, and then
    /// they may answer.
    pub(super) outdated: [BTreeSet<EventId>; ACTORS.len()],
    /// Whether the command that the actor runs has sent an attempt that may be accepted.
    pub(super) exposed: [bool; ACTORS.len()],
    pub(super) given_up: BTreeSet<EventId>,
    pub(super) undone: Option<Undone>,
    pub(super) faults: bool,
    /// What becomes of a push when no fault meets it.
    pub(super) pushes: Pushes,
    /// Whether a command cannot read an attempt that its actor was not told of.
    pub(super) overlooks: bool,
    pub(super) killed: bool,
    pub(super) trace: Vec<String>,
    pub(super) fired: BTreeMap<&'static str, u64>,
    pub(super) answers: BTreeMap<&'static str, u64>,
    pub(super) broken: Option<(Property, String)>,
}

pub(super) type Shared = Rc<RefCell<World>>;

pub(super) fn replica(machine: usize) -> ReplicaId {
    ReplicaId::from_u32(0xaa01 + machine as u32)
}

impl World {
    pub(super) fn new(mut tape: Tape, undone: Option<Undone>) -> Self {
        let mut minted = 0;
        let mut mint = || {
            minted += 1;
            ordered_id(minted)
        };
        let (init, issue) = (mint(), mint());
        let writer = replica(0).to_string();
        let opened = Event::new(&init, "init")
            .replica(&writer)
            .data(json!({"prefix": "sim"}));
        let created = Event::new(&issue, "create")
            .replica(&writer)
            .deps(&[&init])
            .data(Value::from(creation("sim-1")));
        let mut journals: [Vec<Value>; MACHINES] = Default::default();
        journals[0] = vec![opened.json(), created.json()];
        let tree = Tree {
            journals: [2, 0, 0],
            attempts: BTreeSet::new(),
        };
        let mut stores: [Store; MACHINES] = Default::default();
        stores[0].tree = tree.clone();
        // Until the first publication, only the machine that made the tracker can use it.
        let published = !tape.once_in(8);
        Self {
            tape,
            issue: EventId::parse(&issue).expect("a minted id"),
            journals,
            attempts: BTreeMap::new(),
            minted,
            replayed: BTreeMap::new(),
            commits: vec![Commit { parent: None, tree }],
            tip: published.then_some(0),
            flying: Vec::new(),
            stores,
            unanswered: Default::default(),
            outdated: Default::default(),
            exposed: Default::default(),
            given_up: BTreeSet::new(),
            undone,
            faults: true,
            pushes: Pushes::Judged,
            overlooks: false,
            killed: false,
            trace: Vec::new(),
            fired: BTreeMap::new(),
            answers: BTreeMap::new(),
            broken: None,
        }
    }

    pub(super) fn say(&mut self, line: String) {
        self.trace.push(line);
    }

    pub(super) fn breaks(&mut self, property: Property, why: String) {
        if self.undone.is_none() || !property.is_means() {
            self.broken.get_or_insert((property, why));
        }
    }

    pub(super) fn fault(&mut self, name: &'static str, once_in: u32) -> bool {
        let fires = self.faults && self.tape.once_in(once_in);
        if fires {
            self.note(name);
        }
        fires
    }

    pub(super) fn note(&mut self, name: &'static str) {
        *self.fired.entry(name).or_default() += 1;
        self.say(format!("    fault: {name}"));
    }

    pub(super) fn answered(&mut self, how: &'static str) {
        *self.answers.entry(how).or_default() += 1;
    }

    pub(super) fn damage(&mut self, store: usize) -> Error {
        self.stores[store].damaged = true;
        Error::SyncRepoDamaged("simulated".to_owned())
    }

    pub(super) fn tree_at(&self, tip: Option<usize>) -> Tree {
        tip.map(|tip| self.commits[tip].tree.clone())
            .unwrap_or_default()
    }

    pub(super) fn published(&self, attempt: EventId) -> bool {
        let tip = self.tip.map(|tip| &self.commits[tip].tree);
        tip.is_some_and(|tree| tree.attempts.contains(&attempt))
    }

    /// What replaying a store's or a version's events comes to, as every command judges it.
    pub(super) fn replay(&mut self, tree: &Tree) -> Rc<Projection> {
        if let Some(known) = self.replayed.get(tree) {
            return Rc::clone(known);
        }
        let journal = self.journal(tree);
        let projection = Rc::new(project(journal).expect("simulated events replay"));
        self.replayed.insert(tree.clone(), Rc::clone(&projection));
        projection
    }

    pub(super) fn journal(&self, tree: &Tree) -> Journal {
        let mut journal = Journal::new();
        for (machine, held) in tree.journals.iter().enumerate() {
            for event in &self.journals[machine][..*held] {
                let writer = replica(machine);
                journal.add(event.clone(), writer.as_str(), "", JournalOrder::Sequenced);
            }
        }
        for id in &tree.attempts {
            let attempt = &self.attempts[id];
            let writer = replica(ACTORS[attempt.actor]);
            let event = attempt.event.clone();
            journal.add(event, writer.as_str(), "", JournalOrder::Attempt);
        }
        journal
    }

    /// An event by `actor` on what it could read of its store.
    pub(super) fn event(
        &mut self,
        actor: usize,
        tree: &Tree,
        op: &str,
        data: Object,
    ) -> (EventId, Value) {
        let writer = replica(ACTORS[actor]).to_string();
        let causes = self.replay(tree).causes_for(&writer).ids;
        let deps: Vec<String> = causes.iter().map(ToString::to_string).collect();
        self.minted += 1;
        // The clock of a machine may go back.
        let id = match self.tape.once_in(4) {
            true => ordered_id(NOON - self.minted),
            false => ordered_id(NOON + self.minted),
        };
        let event = Event::new(&id, op)
            .replica(&writer)
            .actor(self.actor(actor))
            .deps(&deps)
            .issue(&self.issue.to_string())
            .data(Value::from(data));
        (EventId::parse(&id).expect("a minted id"), event.json())
    }

    fn actor(&self, actor: usize) -> Value {
        json!({"agent": "codex", "thread": (format!("t{actor}"))})
    }

    /// The claim on the issue, if one stands in `tree`, and the actor that made it.
    pub(super) fn claim_in(&mut self, tree: &Tree) -> Option<(EventId, usize)> {
        let projection = self.replay(tree);
        let claim = projection.state().issue(self.issue)?.claim()?.id;
        Some((claim, self.attempts[&claim].actor))
    }

    pub(super) fn claim_payload(&mut self, tree: &Tree, over: Option<EventId>) -> Object {
        let projection = self.replay(tree);
        let issue = projection.state().issue(self.issue).expect("the issue");
        let next = issue.claim_generation().plus_one().expect("a small number");
        let mut data = claim_data("online", next);
        if let Some(over) = over {
            data.insert("takeover".into(), Value::from(over.to_string().as_str()));
            data.insert("reason".into(), Value::from("simulated"));
        }
        data
    }

    pub(super) fn release_payload(claim: EventId) -> Object {
        Fields::new()
            .with("claim", claim.to_string().as_str())
            .into_object()
    }

    /// A push that is not made on the tip is no fast-forward, and never becomes one.
    pub(super) fn may_land(&self, commit: usize) -> bool {
        self.commits[commit].parent == self.tip
    }

    pub(super) fn land(&mut self, commit: usize) -> bool {
        if !self.may_land(commit) && self.undone != Some(Undone::Lease) {
            return false;
        }
        let (before, after) = (self.tree_at(self.tip), self.tree_at(Some(commit)));
        self.tip = Some(commit);
        if !after.holds(&before) {
            let why = format!("version {commit} has {after:?} of {before:?}");
            self.breaks(Property::AcceptedStays, why);
        }
        let new: Vec<EventId> = after
            .attempts
            .difference(&before.attempts)
            .copied()
            .collect();
        for attempt in new {
            self.check_accepted(attempt, &before, &after);
        }
        true
    }

    fn check_accepted(&mut self, attempt: EventId, before: &Tree, after: &Tree) {
        let Attempt { actor, request, .. } = self.attempts[&attempt];
        if self.given_up.contains(&attempt) {
            let why = format!("{attempt} landed after its files were removed");
            self.breaks(Property::GivenUpNeverLands, why);
        }
        let known = (self.unanswered[actor].iter().rev()).find(|id| before.attempts.contains(*id));
        if let Some(known) = known.filter(|known| self.attempts[known].request == request) {
            let why = format!("{attempt} repeats {known}, which nobody was told of");
            self.breaks(Property::AcceptedOnce, why);
        }
        self.end_before(actor, attempt);
        // One made without knowing another may be at odds with it, and so may those after it.
        if after.attempts.iter().any(|id| self.attempts[id].unread) {
            return;
        }
        let standing = self.claim_in(after).map(|(claim, _)| claim);
        let expected = (request.verb != Verb::Release).then_some(attempt);
        let projection = self.replay(after);
        let doubts = projection.state().integrity().len();
        if standing != expected || doubts > 0 {
            let why = format!("{attempt} was accepted, but {standing:?} stands ({doubts} doubts)");
            self.breaks(Property::AcceptedTakesEffect, why);
        }
    }

    /// A command of the actor has succeeded that needed nothing accepted.
    pub(super) fn goes_on(&mut self, actor: usize) {
        let outdated = std::mem::take(&mut self.unanswered[actor]);
        self.outdated[actor].extend(outdated);
    }

    pub(super) fn tell(&mut self, actor: usize, attempt: EventId) {
        self.end_before(actor, attempt);
        self.unanswered[actor].retain(|other| *other != attempt);
        self.outdated[actor].clear();
    }

    fn end_before(&mut self, actor: usize, attempt: EventId) {
        let made = |id: &EventId| self.attempts[id].made;
        let ended = self.unanswered[actor].partition_point(|other| made(other) < made(&attempt));
        self.unanswered[actor].drain(..ended);
    }

    pub(super) fn give_up(&mut self, attempt: EventId) {
        if self.published(attempt) {
            let why = format!("the remote has {attempt}, whose files are removed");
            self.breaks(Property::AcceptedIsNotGivenUp, why);
        }
        self.given_up.insert(attempt);
        let actor = self.attempts[&attempt].actor;
        self.unanswered[actor].retain(|other| *other != attempt);
    }

    pub(super) fn check(&mut self) {
        let unrecorded = self.flying.iter().find(|push| {
            let store = &self.stores[push.store];
            let recorded = push.attempt.is_none_or(|id| store.pending.contains(&id));
            self.may_land(push.commit) && store.lock.get().is_none() && !recorded
        });
        if let Some(push) = unrecorded {
            let why = format!("store {} forgot {:?}", push.store, push.attempt);
            self.breaks(Property::PushIsOnRecord, why);
        }
        let unknown = (0..ACTORS.len()).find_map(|actor| {
            let receipts = &self.stores[ACTORS[actor]].receipts;
            let mut owed = self.unanswered[actor].iter();
            owed.find(|id| self.published(**id) && !receipts.contains(id))
        });
        if let Some(attempt) = unknown {
            let why = format!("{attempt} was accepted, but only its command knows of it");
            self.breaks(Property::UnansweredIsOnRecord, why);
        }
        let remote = self.tree_at(self.tip);
        let ahead = self
            .stores
            .iter()
            .position(|store| !remote.holds(&store.noted));
        if let Some(at) = ahead {
            let why = format!("store {at} notes {:?} of {remote:?}", self.stores[at].noted);
            self.breaks(Property::NotesOnlyWhatIsPublished, why);
        }
    }

    pub(super) fn weather(&mut self) {
        if self.flying.is_empty() || !self.tape.once_in(40) {
            return;
        }
        let at = self.tape.below(self.flying.len());
        let push = self.flying.swap_remove(at);
        let landed = self.land(push.commit);
        self.note(if landed { "landed-late" } else { "displaced" });
    }
}
