//! Which commands run for which actors, and in what order.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::collections::btree_map::Entry;
use std::pin::Pin;
use std::rc::Rc;
use std::task::{Context, Waker};

use super::super::protocol::{Done, coordinate};
use super::effects::Simulated;
use super::offline;
use super::sync::sync;
use super::world::{ACTORS, Property, Pushes, Request, Shared, Undone, Verb, Wording, World};
use crate::synchronise::ROUNDS;
use crate::testing::tape::Tape;

const COMMANDS: usize = 9;
const STEPS: usize = 3000;
/// Enough for all commands to use up their rounds one after another, for a lock they share.
const TURNS: usize = COMMANDS * ROUNDS as usize * 25;

type Command = Pin<Box<dyn Future<Output = ()>>>;

pub(super) struct Outcome {
    pub(super) broken: Option<(Property, String)>,
    pub(super) trace: Vec<String>,
    pub(super) fired: BTreeMap<&'static str, u64>,
    pub(super) answers: BTreeMap<&'static str, u64>,
    pub(super) choices: Vec<u32>,
}

impl Outcome {
    pub(super) fn property(&self) -> Option<Property> {
        self.broken.as_ref().map(|(property, _)| *property)
    }
}

#[derive(Clone, Copy, Debug)]
enum Kind {
    Ownership(Request),
    Offline,
    Sync,
}

const KINDS: [Kind; 10] = {
    const fn ownership(verb: Verb, wording: Wording) -> Kind {
        Kind::Ownership(Request { verb, wording })
    }
    [
        ownership(Verb::Claim, Wording::ByName),
        ownership(Verb::Claim, Wording::Otherwise),
        ownership(Verb::Takeover, Wording::ByName),
        ownership(Verb::Takeover, Wording::Otherwise),
        ownership(Verb::Release, Wording::ByName),
        ownership(Verb::Release, Wording::Otherwise),
        ownership(Verb::Comment, Wording::ByName),
        Kind::Offline,
        Kind::Sync,
        Kind::Sync,
    ]
};

async fn command(shared: Shared, actor: usize, id: usize, kind: Kind) {
    let request = match kind {
        Kind::Ownership(request) => request,
        Kind::Offline | Kind::Sync => {
            let ended = match kind {
                Kind::Offline => offline::write(&shared, actor, id).await,
                _ => sync(&shared, actor, id).await,
            };
            let line = format!("#{id} answers {ended:?}");
            return shared.borrow_mut().say(line);
        }
    };
    let mut on = Simulated::new(Rc::clone(&shared), actor, id, request);
    let ended = coordinate(&mut on).await;
    on.check_ended(&ended);
    let (answer, receipt) = match &ended {
        Ok(Done::Built(answer)) => (format!("{answer:?}"), None),
        Ok(Done::Confirmed { attempt, .. }) => (format!("confirmed {attempt}"), Some(*attempt)),
        Ok(Done::Recognized(attempt)) => (format!("recognized {attempt}"), Some(*attempt)),
        Err(stopped) => (format!("{stopped:?}"), None),
    };
    if receipt.is_some() {
        on.turn("print the answer").await;
    }
    let mut world = shared.borrow_mut();
    world.answered(on.how(&ended));
    world.say(format!("#{id} answers {answer}"));
    if let Some(receipt) = receipt {
        world.stores[ACTORS[actor]].receipts.remove(&receipt);
        world.tell(actor, receipt);
    }
}

fn step(shared: &Shared, running: &mut BTreeMap<usize, Command>, actor: usize) {
    let Some(command) = running.get_mut(&actor) else {
        return;
    };
    let done = command
        .as_mut()
        .poll(&mut Context::from_waker(Waker::noop()))
        .is_ready();
    let dies = !done && {
        let mut world = shared.borrow_mut();
        // A crash does the most harm between a push and the answer.
        let once_in = if world.exposed[actor] { 12 } else { 100 };
        std::mem::take(&mut world.killed) || world.fault("crash", once_in)
    };
    if done || dies {
        running.remove(&actor);
        shared.borrow_mut().exposed[actor] = false;
    }
    shared.borrow_mut().check();
}

/// The request that the actor made last and has no answer to.
fn unanswered(world: &World, actor: usize) -> Option<Kind> {
    let latest = world.unanswered[actor].last()?;
    Some(Kind::Ownership(world.attempts[latest].request))
}

/// What would undo the request that the actor made last and has no answer to.
fn opposite(world: &World, actor: usize) -> Option<Kind> {
    let latest = world.unanswered[actor].last()?;
    let verb = match world.attempts[latest].request.verb {
        Verb::Release => Verb::Claim,
        Verb::Claim | Verb::Takeover | Verb::Comment => Verb::Release,
    };
    let wording = Wording::ByName;
    Some(Kind::Ownership(Request { verb, wording }))
}

/// Mostly a request that has no answer yet, the latest or the earliest.
fn next(world: &mut World, actor: usize) -> Kind {
    let again = match world.tape.below(8) {
        0..=2 => unanswered(world, actor),
        3 | 4 => {
            let earliest = world.unanswered[actor].first();
            earliest.map(|earliest| Kind::Ownership(world.attempts[earliest].request))
        }
        5 | 6 => opposite(world, actor),
        _ => None,
    };
    again.unwrap_or_else(|| KINDS[world.tape.below(KINDS.len())])
}

/// Runs a command until it has sent an attempt, and then leaves it there.
fn sent(shared: &Shared, actor: usize, id: usize, verb: Verb, pushes: Pushes) -> Command {
    shared.borrow_mut().pushes = pushes;
    let wording = Wording::ByName;
    let kind = Kind::Ownership(Request { verb, wording });
    let mut sending: Command = Box::pin(command(Rc::clone(shared), actor, id, kind));
    let mut waits = Context::from_waker(Waker::noop());
    let mut turns = 0..TURNS;
    while !shared.borrow().exposed[actor] && sending.as_mut().poll(&mut waits).is_pending() {
        if turns.next().is_none() {
            let why = format!("#{id} neither sends anything nor ends");
            shared.borrow_mut().breaks(Property::CommandsFinish, why);
            break;
        }
    }
    let mut world = shared.borrow_mut();
    world.exposed[actor] = false;
    world.pushes = Pushes::Judged;
    world.say(format!("#{id} for t{actor} has sent its attempt: {kind:?}"));
    sending
}

/// Leaves an actor with an accepted attempt that it was not told of, and with a later one whose
/// push is still on its way. Whoever shares its store then writes offline.
fn die_twice(shared: &Shared) {
    let actor = shared.borrow_mut().tape.below(ACTORS.len());
    drop(sent(shared, actor, COMMANDS, Verb::Claim, Pushes::Judged));
    let (id, on_its_way) = (COMMANDS + 1, Pushes::Held);
    drop(sent(shared, actor, id, Verb::Release, on_its_way));
    let shares = |other: &usize| *other != actor && ACTORS[*other] == ACTORS[actor];
    if let Some(neighbour) = (0..ACTORS.len()).find(shares) {
        let writing = command(Rc::clone(shared), neighbour, COMMANDS + 2, Kind::Offline);
        finish(
            shared,
            BTreeMap::from([(neighbour, Box::pin(writing) as Command)]),
        );
    }
}

/// An actor that was told neither of its claim nor of its release writes something else, and then
/// asks for the claim again.
fn go_on(shared: &Shared) {
    let actor = shared.borrow_mut().tape.below(ACTORS.len());
    drop(sent(shared, actor, COMMANDS, Verb::Claim, Pushes::Judged));
    let id = COMMANDS + 1;
    drop(sent(shared, actor, id, Verb::Release, Pushes::Judged));
    let by_name = |verb| {
        let wording = Wording::ByName;
        Kind::Ownership(Request { verb, wording })
    };
    let comments = match shared.borrow_mut().tape.once_in(2) {
        true => Kind::Offline,
        false => by_name(Verb::Comment),
    };
    shared.borrow_mut().faults = true;
    for (id, kind) in [(id + 1, comments), (id + 2, by_name(Verb::Claim))] {
        let asking = command(Rc::clone(shared), actor, id, kind);
        finish(
            shared,
            BTreeMap::from([(actor, Box::pin(asking) as Command)]),
        );
    }
}

/// Leaves an actor with two accepted attempts that it was not told of, of which the later was made
/// without knowing of the earlier.
fn overlook(shared: &Shared) {
    let actor = shared.borrow_mut().tape.below(ACTORS.len());
    drop(sent(shared, actor, COMMANDS, Verb::Claim, Pushes::Judged));
    shared.borrow_mut().overlooks = true;
    let id = COMMANDS + 1;
    drop(sent(shared, actor, id, Verb::Takeover, Pushes::Judged));
    shared.borrow_mut().overlooks = false;
}

/// A command waits, not having heard that its attempt was accepted, while another of the same
/// store dies with its push still on its way.
fn overlap(shared: &Shared, running: &mut BTreeMap<usize, Command>) {
    let waiting = sent(shared, 0, COMMANDS, Verb::Claim, Pushes::Unheard);
    running.insert(0, waiting);
    let (id, on_its_way) = (COMMANDS + 1, Pushes::Held);
    drop(sent(shared, 1, id, Verb::Takeover, on_its_way));
}

/// Starts some schedules where chance seldom gets.
fn begin(shared: &Shared, running: &mut BTreeMap<usize, Command>) {
    let start = shared.borrow_mut().tape.below(24);
    shared.borrow_mut().faults = false;
    match start {
        17 | 18 => go_on(shared),
        19 => overlook(shared),
        20..=22 => die_twice(shared),
        23 => overlap(shared, running),
        _ => {}
    }
    shared.borrow_mut().faults = true;
}

fn explore(shared: &Shared) {
    // An actor runs one command at a time.
    let mut running: BTreeMap<usize, Command> = BTreeMap::new();
    if shared.borrow_mut().tape.once_in(50) {
        let mut world = shared.borrow_mut();
        world.pushes = Pushes::Rejected;
        world.faults = false;
        world.say("the remote rejects every push".to_owned());
    } else {
        begin(shared, &mut running);
    }
    let mut started = 0;
    for _ in 0..STEPS {
        let mut world = shared.borrow_mut();
        if world.broken.is_some() || (started == COMMANDS && running.is_empty()) {
            return;
        }
        if world.tape.is_over() {
            break;
        }
        world.weather();
        if started < COMMANDS && world.tape.below(8) == 7 {
            let actor = world.tape.below(ACTORS.len());
            if let Entry::Vacant(idle) = running.entry(actor) {
                let kind = next(&mut world, actor);
                world.say(format!("#{started} starts for t{actor}: {kind:?}"));
                let command = command(Rc::clone(shared), actor, started, kind);
                idle.insert(Box::pin(command));
                started += 1;
            }
        }
        let actors: Vec<usize> = running.keys().copied().collect();
        if actors.is_empty() {
            continue;
        }
        let actor = actors[world.tape.below(actors.len())];
        drop(world);
        step(shared, &mut running, actor);
    }
    finish(shared, running);
}

/// Every command by turns, since one may wait for a lock that another holds.
fn finish(shared: &Shared, mut running: BTreeMap<usize, Command>) {
    for _ in 0..TURNS {
        if running.is_empty() || shared.borrow().broken.is_some() {
            return;
        }
        for actor in running.keys().copied().collect::<Vec<_>>() {
            step(shared, &mut running, actor);
        }
    }
    let why = format!("those of {:?} never finish", running.keys());
    shared.borrow_mut().breaks(Property::CommandsFinish, why);
}

/// Without further faults, every push on its way arrives, whoever has no answer asks again, and
/// two syncs of each store settle all.
fn settle(shared: &Shared) {
    {
        let mut world = shared.borrow_mut();
        world.faults = false;
        world.pushes = Pushes::Judged;
        for push in std::mem::take(&mut world.flying) {
            world.land(push.commit);
        }
        world.say("settling".to_owned());
    }
    let mut id = COMMANDS + 4;
    let mut alone = |actor: usize, kind: Kind| {
        let command = command(Rc::clone(shared), actor, id, kind);
        finish(
            shared,
            BTreeMap::from([(actor, Box::pin(command) as Command)]),
        );
        id += 1;
    };
    for actor in 0..ACTORS.len() {
        let again = unanswered(&shared.borrow(), actor);
        if let Some(kind) = again {
            alone(actor, kind);
        }
    }
    for actor in (0..ACTORS.len()).chain(0..ACTORS.len()) {
        alone(actor, Kind::Sync);
    }
    let mut world = shared.borrow_mut();
    let remote = world.tree_at(world.tip);
    let apart =
        (world.stores.iter()).position(|store| store.tree != remote || !store.pending.is_empty());
    if let Some(at) = apart {
        let store = &world.stores[at];
        let why = format!("store {at} holds {:?} and {:?}", store.tree, store.pending);
        world.breaks(Property::StoresConverge, why);
    }
}

pub(super) fn run(tape: Tape, undone: Option<Undone>) -> Outcome {
    let shared = Rc::new(RefCell::new(World::new(tape, undone)));
    explore(&shared);
    if shared.borrow().broken.is_none() {
        settle(&shared);
    }
    finish_outcome(shared)
}

pub(super) fn run_misclassified_claim_retry() -> Outcome {
    let shared = Rc::new(RefCell::new(World::new(
        Tape::seeded(1),
        Some(Undone::Recognize),
    )));
    {
        let mut world = shared.borrow_mut();
        world.faults = false;
        world.tip = Some(0);
    }
    drop(sent(&shared, 0, 0, Verb::Claim, Pushes::Judged));
    let retry = Kind::Ownership(Request {
        verb: Verb::Claim,
        wording: Wording::ByName,
    });
    let command = command(Rc::clone(&shared), 0, 1, retry);
    finish(&shared, BTreeMap::from([(0, Box::pin(command) as Command)]));
    finish_outcome(shared)
}

fn finish_outcome(shared: Shared) -> Outcome {
    let world = Rc::into_inner(shared).expect("no command outlives its schedule");
    let world = world.into_inner();
    Outcome {
        broken: world.broken,
        trace: world.trace,
        fired: world.fired,
        answers: world.answers,
        choices: world.tape.into_choices(),
    }
}
