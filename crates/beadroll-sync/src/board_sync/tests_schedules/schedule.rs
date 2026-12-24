//! Which commands run on which stores, and in what order.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::pin::Pin;
use std::rc::Rc;
use std::task::{Context, Waker};

use super::super::protocol::{LockBudget, exchange, pull};
use super::super::pull::SeededTip;
use super::effects::{Simulated, Task};
use super::world::{Property, STORES, Shared, Undone, World, take};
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
    pub(super) choices: Vec<u32>,
}

impl Outcome {
    pub(super) fn property(&self) -> Option<Property> {
        self.broken.as_ref().map(|(property, _)| *property)
    }
}

#[derive(Clone, Copy, Debug)]
enum Kind {
    Post,
    /// After a pull, as a write makes one to seed its exchange.
    SeededPost,
    Sync,
    SeededSync,
    Pull,
}

async fn pulled(shared: &Shared, store: usize, id: usize) -> Option<SeededTip> {
    let mut on = Simulated::new(Rc::clone(shared), store, id, Task::Pull);
    on.turn("take transport.lock").await;
    let transport = Rc::clone(&shared.borrow().stores[store].transport);
    let _transport_lock = take(transport, id, LockBudget::Round).await;
    let pulled = pull(&mut on).await;
    on.check_handed_on("answer");
    on.check_pulled(&pulled);
    let tip = pulled.ok()?.tip;
    Some(SeededTip::from_binding(&shared.borrow().binding, tip))
}

async fn command(shared: Shared, store: usize, id: usize, kind: Kind) {
    let seeded = match kind {
        Kind::Post | Kind::Sync => None,
        Kind::SeededPost | Kind::SeededSync => pulled(&shared, store, id).await,
        Kind::Pull => {
            pulled(&shared, store, id).await;
            let line = format!("#{id} answers its pull");
            return shared.borrow_mut().say(line);
        }
    };
    let mut on = Simulated::new(Rc::clone(&shared), store, id, Task::Exchange);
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
        std::mem::take(&mut world.killed) || world.fault("crash", 150)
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
            let kinds = [
                Kind::Post,
                Kind::SeededPost,
                Kind::Sync,
                Kind::SeededSync,
                Kind::Pull,
            ];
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
    for _ in 0..TURNS {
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
