use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::future::poll_fn;
use std::pin::Pin;
use std::rc::Rc;
use std::task::{Context, Poll, Waker};

use beadroll_core::board::DEFAULT_BOARD_REF;
use beadroll_core::id::ReplicaId;
use beadroll_git::{ObjectFormat, Oid, REGULAR_BLOB, TreeEntry};
use beadroll_store::{
    BoardBinding, BoardMeta, PublishedPin, PublishedState, SegmentDigest, UncertainPush,
};

use super::super::protocol::{LockBudget, exchange};
use super::super::pull::{Landing, ReconciledUncertain, SeededTip};
use super::effects::Simulated;
use super::tape::Tape;
use crate::error::Error;

pub(super) const STORES: usize = 3;
const COMMANDS: usize = 7;
const STEPS: usize = 3000;

/// How many events of each store's replica a journal holds. Only its own store appends to a
/// replica, so the count names the content.
pub(super) type Log = [u64; STORES];

pub(super) fn holds(log: &Log, all_of: &Log) -> bool {
    log.iter().zip(all_of).all(|(has, needs)| has >= needs)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Property {
    ConfirmedReachedTheRemote,
    DoesWhatIsDue,
    AnswersWithWhatItPublished,
    ConfirmedLeavesNothingToSettle,
    PublicationIsOnRecord,
    UnconfirmedCannotLand,
    UnconfirmedLeavesNoMarker,
    ForgetLosesNothing,
    PushOnlyAdds,
    PushIsOnRecord,
    DirtyUntilRecorded,
    NoNetworkUnderWsLock,
    ValidatedStateIsHandedOn,
    RetrySeesTheRemoteMove,
    JudgesPushesAfresh,
    WarnsOfWhatFailed,
    RoundsAreCounted,
    CommandsFinish,
    SettledSyncConfirms,
    StoresConverge,
    SettledStoreMayBeForgotten,
}

/// An effect that does not do what the exchange relies on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Undone {
    DirtyMark,
    /// Both the pruning and the record: either one alone keeps a forget safe.
    DigestsBeforePush,
    Marker,
    /// Only while an earlier push is on record, whose marker then stands for both.
    LaterMarker,
    PriorMarker,
    UncertainAnswer,
    FetchAfterRejection,
    /// A store then publishes a tree without what the remote has gained.
    Merge,
    /// A store then publishes only what it wrote, not what a rollback took from the remote.
    OthersEvents,
}

pub(super) struct Commit {
    pub(super) parent: Option<usize>,
    pub(super) log: Log,
}

pub(super) struct Flying {
    pub(super) lease: usize,
    pub(super) commit: usize,
    pub(super) store: usize,
    /// Its store has seen the remote elsewhere than on the lease, and may forget the push. A
    /// rollback to the lease lets it land even so, which adds only events its store still holds.
    pub(super) displaced: bool,
}

#[derive(Default)]
pub(super) struct Store {
    pub(super) log: Log,
    pub(super) meta: BoardMeta,
    pub(super) dirty: bool,
    pub(super) marker: Option<UncertainPush>,
    pub(super) cached: Option<usize>,
    /// Damage to `sync.git` lasts until a command rebuilds it.
    pub(super) damaged: bool,
    /// What the remote last showed this store: a fetched tip, an accepted push, or no board.
    pub(super) seen: Option<usize>,
    pub(super) transport: Holder,
    pub(super) ws: Holder,
}

/// The command that holds a lock.
pub(super) type Holder = Rc<Cell<Option<usize>>>;

pub(super) struct Lock {
    held: Holder,
    pub(super) budget: LockBudget,
}

impl Drop for Lock {
    fn drop(&mut self) {
        self.held.set(None);
    }
}

pub(super) async fn take(held: Holder, id: usize, budget: LockBudget) -> Lock {
    poll_fn(|_| match held.get() {
        Some(_) => Poll::Pending,
        None => {
            held.set(Some(id));
            Poll::Ready(())
        }
    })
    .await;
    Lock { held, budget }
}

pub(super) struct Outcome {
    pub(super) broken: Option<(Property, String)>,
    pub(super) trace: Vec<String>,
    pub(super) fired: BTreeMap<&'static str, u64>,
    pub(super) choices: Vec<u32>,
}

impl Outcome {
    pub(super) fn property(&self) -> Option<Property> {
        self.broken.as_ref().map(|(property, _)| *property)
    }
}

pub(super) struct World {
    pub(super) tape: Tape,
    pub(super) binding: BoardBinding,
    pub(super) commits: Vec<Commit>,
    pub(super) trees: Vec<Log>,
    /// Every tip the remote has had, `None` while its ref is deleted.
    pub(super) tips: Vec<Option<usize>>,
    pub(super) flying: Vec<Flying>,
    pub(super) stores: [Store; STORES],
    pub(super) undone: Option<Undone>,
    pub(super) faults: bool,
    pub(super) rejects_all: bool,
    pub(super) settling: bool,
    pub(super) killed: bool,
    trace: Vec<String>,
    fired: BTreeMap<&'static str, u64>,
    broken: Option<(Property, String)>,
}

pub(super) type Shared = Rc<RefCell<World>>;
type Command = Pin<Box<dyn Future<Output = ()>>>;

fn path_of(replica: usize) -> String {
    let id = ReplicaId::from_u32(0xaa01 + replica as u32);
    format!("events/{id}/000001.jsonl")
}

fn numbered(kind: u8, number: u64) -> Oid {
    Oid::parse(&format!("{kind:08x}{number:032x}")).expect("forty hexadecimal digits")
}

pub(super) fn commit_oid(commit: usize) -> Oid {
    numbered(1, commit as u64)
}

pub(super) fn tree_oid(tree: usize) -> Oid {
    numbered(0xff, tree as u64)
}

/// Which commit or tree an id names.
pub(super) fn number_of(oid: &Oid) -> usize {
    let number = &oid.as_str()[8..];
    usize::from_str_radix(number, 16).expect("the number of a commit or tree")
}

fn segment(replica: usize, events: u64) -> (String, SegmentDigest) {
    let oid = numbered(2 + replica as u8, events);
    (path_of(replica), SegmentDigest { len: events, oid })
}

pub(super) fn digests(log: &Log) -> BTreeMap<String, SegmentDigest> {
    (log.iter().enumerate())
        .filter(|(_, events)| **events > 0)
        .map(|(replica, events)| segment(replica, *events))
        .collect()
}

pub(super) fn listing(log: &Log) -> Vec<TreeEntry> {
    (digests(log).into_iter())
        .map(|(path, digest)| TreeEntry {
            mode: REGULAR_BLOB,
            path: path.into_bytes(),
            oid: digest.oid,
        })
        .collect()
}

impl World {
    fn new(tape: Tape, undone: Option<Undone>) -> Self {
        let binding = BoardBinding {
            format: 2,
            kind: "board".to_owned(),
            store_id: "0".repeat(16),
            generation: "0".repeat(16),
            binding_epoch: 1,
            replica: ReplicaId::from_u32(0xaa01),
            workspace: "simulated".to_owned(),
            prefix: "sim".to_owned(),
            object_format: ObjectFormat::Sha1,
            ref_name: DEFAULT_BOARD_REF.to_owned(),
            remote: "origin".to_owned(),
            endpoint: "/simulated".to_owned(),
            ssh_command: None,
        };
        let opened = Commit {
            parent: None,
            log: [0; STORES],
        };
        Self {
            tape,
            binding,
            commits: vec![opened],
            trees: Vec::new(),
            tips: vec![Some(0)],
            flying: Vec::new(),
            stores: Default::default(),
            undone,
            faults: true,
            rejects_all: false,
            settling: false,
            killed: false,
            trace: Vec::new(),
            fired: BTreeMap::new(),
            broken: None,
        }
    }

    pub(super) fn say(&mut self, line: String) {
        self.trace.push(line);
    }

    pub(super) fn breaks(&mut self, property: Property, why: String) {
        self.broken.get_or_insert((property, why));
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

    pub(super) fn tip(&self) -> Option<usize> {
        self.tips.last().copied().flatten()
    }

    /// A deleted ref displaces no push: a store that finds none keeps its marker.
    pub(super) fn show(&mut self, store: usize, tip: Option<usize>) {
        self.stores[store].seen = tip;
        for push in &mut self.flying {
            push.displaced |= push.store == store && tip.is_some_and(|tip| tip != push.lease);
        }
    }

    pub(super) fn damage(&mut self, store: usize) -> Error {
        self.stores[store].damaged = true;
        self.stores[store].cached = None;
        Error::SyncRepoDamaged("simulated".to_owned())
    }

    pub(super) fn land(&mut self, lease: usize, commit: usize) -> bool {
        let lands = self.tip() == Some(lease);
        if lands {
            let (theirs, ours) = (self.commits[lease].log, self.commits[commit].log);
            if !holds(&ours, &theirs) {
                let why = format!("push {commit} leaves {ours:?} of {theirs:?}");
                self.breaks(Property::PushOnlyAdds, why);
            }
            self.tips.push(Some(commit));
        }
        lands
    }

    /// How many events a commit adds to its parent.
    pub(super) fn added(&self, commit: usize) -> i64 {
        let events = |at: usize| self.commits[at].log.iter().sum::<u64>() as i64;
        events(commit) - self.commits[commit].parent.map_or(0, events)
    }

    pub(super) fn published(&self, log: &Log) -> PublishedState {
        PublishedState {
            pin: PublishedPin::from_binding(&self.binding),
            segments: digests(log),
        }
    }

    pub(super) fn reconciled(&self, marker: &UncertainPush, tip: &Oid) -> ReconciledUncertain {
        let attempt = number_of(&marker.commit_oid);
        let mut ancestor = Some(number_of(tip));
        while let Some(at) = ancestor
            && at != attempt
        {
            ancestor = self.commits[at].parent;
        }
        let landing = match ancestor {
            Some(_) => Landing::Landed,
            None => Landing::Absent,
        };
        ReconciledUncertain::judge(marker.clone(), tip, landing)
    }

    /// A pull that ended before the command began, as a write makes one to seed its exchange.
    fn pull(&mut self, store: usize) -> Option<SeededTip> {
        let tip = self.tip()?;
        let pulling = &self.stores[store];
        let busy = pulling.transport.get().is_some() || pulling.ws.get().is_some();
        if busy || pulling.damaged {
            return None;
        }
        let theirs = self.commits[tip].log;
        let oid = commit_oid(tip);
        let settled = (pulling.marker.as_ref()).is_some_and(|marker| {
            let judged = self.reconciled(marker, &oid);
            !matches!(judged, ReconciledUncertain::StillInFlight(_))
        });
        let published = self.published(&theirs);
        let pulling = &mut self.stores[store];
        for (ours, theirs) in pulling.log.iter_mut().zip(theirs) {
            *ours = theirs.max(*ours);
        }
        if settled {
            pulling.marker = None;
        }
        pulling.meta.published_state = Some(published);
        pulling.dirty = false;
        pulling.cached = Some(tip);
        self.show(store, Some(tip));
        Some(SeededTip::from_binding(&self.binding, oid))
    }

    /// What `forget_board` asks before it deletes a store without `--force`.
    fn may_forget(&self, store: &Store) -> bool {
        let free = store.transport.get().is_none() && store.ws.get().is_none();
        free && !store.dirty && store.marker.is_none() && self.on_record(store)
    }

    fn on_record(&self, store: &Store) -> bool {
        let published = store.meta.published_state.as_ref();
        (digests(&store.log).iter()).all(|(path, digest)| {
            published.is_some_and(|published| published.segments.get(path) == Some(digest))
        })
    }

    fn check(&mut self) {
        for (at, store) in self.stores.iter().enumerate() {
            let remote = store.seen.map_or([0; STORES], |tip| self.commits[tip].log);
            if self.may_forget(store) && !holds(&remote, &store.log) {
                let why = format!("store {at} holds {:?}, the remote {remote:?}", store.log);
                return self.breaks(Property::ForgetLosesNothing, why);
            }
        }
        let unrecorded = self.flying.iter().find(|push| {
            let store = &self.stores[push.store];
            let recorded = store
                .marker
                .as_ref()
                .and_then(|marker| marker.fetched_tip.as_ref());
            let covered = recorded.is_some_and(|lease| number_of(lease) == push.lease);
            !push.displaced && store.transport.get().is_none() && !covered
        });
        if let Some(push) = unrecorded {
            let why = format!("store {} forgot its push {}", push.store, push.commit);
            self.breaks(Property::PushIsOnRecord, why);
        }
    }

    fn weather(&mut self) {
        if !self.flying.is_empty() && self.tape.once_in(50) {
            let at = self.tape.below(self.flying.len());
            let push = self.flying.swap_remove(at);
            let landed = self.land(push.lease, push.commit);
            self.note(match (landed, push.displaced) {
                (true, true) => "landed-after-rollback",
                (true, false) => "landed-late",
                (false, _) => "displaced",
            });
        }
        if !self.tape.once_in(80) {
            return;
        }
        match self.tip() {
            None => {
                let before = self.tips.iter().rev().find_map(|tip| *tip);
                self.tips.push(before);
                self.note("ref-restored");
            }
            Some(_) if self.tape.below(3) == 2 => {
                self.tips.push(None);
                self.note("ref-deleted");
            }
            Some(tip) => {
                if let Some(parent) = self.commits[tip].parent {
                    self.tips.push(Some(parent));
                    self.note("rolled-back");
                }
            }
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum Kind {
    Post,
    SeededPost,
    Sync,
    SeededSync,
}

async fn command(shared: Shared, store: usize, id: usize, kind: Kind) {
    let mut on = Simulated::new(Rc::clone(&shared), store, id);
    let seeded = match kind {
        Kind::SeededPost | Kind::SeededSync => shared.borrow_mut().pull(store),
        Kind::Post | Kind::Sync => None,
    };
    let posts = matches!(kind, Kind::Post | Kind::SeededPost);
    if posts {
        let ws = Rc::clone(&shared.borrow().stores[store].ws);
        let _lock = take(ws, id, LockBudget::Round).await;
        on.turn("append").await;
        shared.borrow_mut().stores[store].log[store] += 1;
    }
    // A sync answers for what the store held when it began, a post for its own event.
    let held = shared.borrow().stores[store].log;
    let answers_for = std::array::from_fn(|at| if posts && at != store { 0 } else { held[at] });
    on.turn("take transport.lock").await;
    let transport = Rc::clone(&shared.borrow().stores[store].transport);
    let _transport_lock = take(transport, id, LockBudget::Round).await;
    let began = shared.borrow().tips.len() - 1;
    let ended = exchange(&mut on, seeded).await;
    on.check_handed_on("answer");
    on.check_shown("answer");
    on.answer(&ended, &answers_for, began);
    on.check_ended(&ended);
}

fn step(shared: &Shared, running: &mut BTreeMap<usize, Command>, id: usize) {
    let Some(command) = running.get_mut(&id) else {
        return;
    };
    let done = command
        .as_mut()
        .poll(&mut Context::from_waker(Waker::noop()))
        .is_ready();
    let dies = !done && {
        let mut world = shared.borrow_mut();
        std::mem::take(&mut world.killed) || world.fault("crash", 40)
    };
    if done || dies {
        running.remove(&id);
    }
    shared.borrow_mut().check();
}

fn explore(shared: &Shared) {
    if shared.borrow_mut().tape.once_in(50) {
        let mut world = shared.borrow_mut();
        // Any other fault, or a deleted ref, would end most exchanges long before their last round.
        world.rejects_all = true;
        world.faults = false;
        world.say("the remote rejects every push".to_owned());
    }
    let mut running: BTreeMap<usize, Command> = BTreeMap::new();
    let mut started = 0;
    for _ in 0..STEPS {
        let mut world = shared.borrow_mut();
        if world.broken.is_some() || (started == COMMANDS && running.is_empty()) {
            return;
        }
        if world.tape.is_over() {
            break;
        }
        if !world.rejects_all {
            world.weather();
        }
        if started < COMMANDS && world.tape.below(8) == 7 {
            let store = world.tape.below(STORES);
            let kinds = [Kind::Post, Kind::SeededPost, Kind::Sync, Kind::SeededSync];
            let kind = kinds[world.tape.below(kinds.len())];
            world.say(format!("#{started} starts on store {store}: {kind:?}"));
            let command = command(Rc::clone(shared), store, started, kind);
            running.insert(started, Box::pin(command));
            started += 1;
        }
        let ids: Vec<usize> = running.keys().copied().collect();
        if ids.is_empty() {
            continue;
        }
        let id = ids[world.tape.below(ids.len())];
        drop(world);
        step(shared, &mut running, id);
    }
    finish(shared, running);
}

/// Every command by turns, since one may wait for a lock that another holds.
fn finish(shared: &Shared, mut running: BTreeMap<usize, Command>) {
    for _ in 0..STEPS {
        if running.is_empty() || shared.borrow().broken.is_some() {
            return;
        }
        for id in running.keys().copied().collect::<Vec<_>>() {
            step(shared, &mut running, id);
        }
    }
    let why = format!("{:?} never finish", running.keys());
    shared.borrow_mut().breaks(Property::CommandsFinish, why);
}

/// Without further faults, every push on its way arrives, and two syncs of each store settle all.
fn settle(shared: &Shared) {
    {
        let mut world = shared.borrow_mut();
        world.faults = false;
        world.rejects_all = false;
        world.settling = true;
        for push in std::mem::take(&mut world.flying) {
            world.land(push.lease, push.commit);
        }
        if world.tip().is_none() {
            let before = world.tips.iter().rev().find_map(|tip| *tip);
            world.tips.push(before);
        }
        world.say("settling".to_owned());
    }
    for (id, store) in (0..STORES).chain(0..STORES).enumerate() {
        let id = COMMANDS + id;
        let command = command(Rc::clone(shared), store, id, Kind::Sync);
        finish(shared, BTreeMap::from([(id, Box::pin(command) as Command)]));
    }
    let mut world = shared.borrow_mut();
    let remote = world.tip().map(|tip| world.commits[tip].log);
    let apart = (world.stores.iter()).position(|store| Some(store.log) != remote);
    if let Some(at) = apart {
        let log = world.stores[at].log;
        let why = format!("store {at} holds {log:?}, not {remote:?}");
        world.breaks(Property::StoresConverge, why);
    }
    let kept = (world.stores.iter()).position(|store| !world.may_forget(store));
    if let Some(at) = kept {
        let store = &world.stores[at];
        let why = format!("store {at}: dirty {}, {:?}", store.dirty, store.marker);
        world.breaks(Property::SettledStoreMayBeForgotten, why);
    }
}

pub(super) fn run(tape: Tape, undone: Option<Undone>) -> Outcome {
    let shared = Rc::new(RefCell::new(World::new(tape, undone)));
    explore(&shared);
    if shared.borrow().broken.is_none() {
        settle(&shared);
    }
    let world = Rc::into_inner(shared).expect("no command outlives its schedule");
    let world = world.into_inner();
    Outcome {
        broken: world.broken,
        trace: world.trace,
        fired: world.fired,
        choices: world.tape.into_choices(),
    }
}
