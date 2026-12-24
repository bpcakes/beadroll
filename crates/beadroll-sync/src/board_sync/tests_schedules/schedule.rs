//! Which commands run on which stores, and in what order.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::pin::Pin;
use std::rc::Rc;
use std::task::{Context, Waker};

use super::super::protocol::{LockBudget, exchange, pull};
use super::super::pull::SeededTip;
use super::effects::{Simulated, Task};
use super::world::{Log, Property, STORES, Shared, Undone, World, take};
use crate::board_tx::{BoardWriteMode, is_pre_write_pull_fallback};
use crate::error::Error;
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

#[derive(Clone, Copy)]
enum Adds {
    AnEvent,
    Nothing,
}

#[derive(Clone, Copy, Debug)]
enum Kind {
    Post(BoardWriteMode),
    /// A write that turns out to add nothing, and publishes what the store still has to.
    AddsNothing,
    Sync,
    Pull,
}

fn tips(shared: &Shared) -> usize {
    shared.borrow().tips.len() - 1
}

fn says(shared: &Shared, id: usize, answer: &str) {
    let line = format!("#{id} answers {answer}");
    shared.borrow_mut().say(line);
}

async fn pulled(shared: &Shared, store: usize, id: usize) -> Result<SeededTip, Error> {
    let mut on = Simulated::new(Rc::clone(shared), store, id, Task::Pull);
    on.turn("take transport.lock").await;
    let transport = Rc::clone(&shared.borrow().stores[store].transport);
    let _transport_lock = take(transport, id, LockBudget::Round).await;
    let pulled = pull(&mut on).await;
    on.check_handed_on("answer");
    on.check_pulled(&pulled);
    let tip = pulled?.tip;
    Ok(SeededTip::from_binding(&shared.borrow().binding, tip))
}

async fn exchanged(
    shared: &Shared,
    store: usize,
    id: usize,
    seeded: Option<SeededTip>,
    answers_for: &Log,
) {
    let mut on = Simulated::new(Rc::clone(shared), store, id, Task::Exchange);
    on.turn("take transport.lock").await;
    let transport = Rc::clone(&shared.borrow().stores[store].transport);
    let _transport_lock = take(transport, id, LockBudget::Round).await;
    let began = tips(shared);
    let ended = exchange(&mut on, seeded).await;
    on.check_handed_on("answer");
    on.check_shown("answer");
    on.answer(&ended, answers_for, began);
    on.check_ended(&ended);
}

/// Goes as far as a write in `board_tx`: a pull that fails ends it before it appends, unless only
/// the remote was out of reach and the write can do without. Its event then waits for a later sync.
async fn write(shared: &Shared, store: usize, id: usize, mode: BoardWriteMode, adds: Adds) {
    let began = tips(shared);
    let seeded = match mode {
        BoardWriteMode::Offline => None,
        BoardWriteMode::Online | BoardWriteMode::RequirePull => {
            match pulled(shared, store, id).await {
                Ok(seeded) => Some(seeded),
                Err(error)
                    if mode == BoardWriteMode::Online && is_pre_write_pull_fallback(&error) =>
                {
                    None
                }
                Err(_) => return says(shared, id, "that it wrote nothing"),
            }
        }
    };
    let on = Simulated::new(Rc::clone(shared), store, id, Task::Exchange);
    let (held, unpublished) = {
        let ws = Rc::clone(&shared.borrow().stores[store].ws);
        let _lock = take(ws, id, LockBudget::Round).await;
        match adds {
            Adds::AnEvent => {
                on.turn("append").await;
                shared.borrow_mut().stores[store].log[store] += 1;
            }
            Adds::Nothing => on.turn("look for what is unpublished").await,
        }
        let world = shared.borrow();
        let store = &world.stores[store];
        (store.log, world.has_unpublished(store))
    };
    if seeded.is_none() {
        return says(shared, id, "Unconfirmed, and leaves it at that");
    }
    let answers_for = match adds {
        Adds::AnEvent => std::array::from_fn(|at| if at == store { held[at] } else { 0 }),
        Adds::Nothing => held,
    };
    if !unpublished {
        on.check_up_to_date(&answers_for, began);
        return says(shared, id, "Confirmed, with nothing to publish");
    }
    exchanged(shared, store, id, seeded, &answers_for).await;
}

async fn command(shared: Shared, store: usize, id: usize, kind: Kind) {
    match kind {
        Kind::Post(mode) => write(&shared, store, id, mode, Adds::AnEvent).await,
        Kind::AddsNothing => {
            write(&shared, store, id, BoardWriteMode::Online, Adds::Nothing).await;
        }
        Kind::Sync => {
            // It answers for what the store held when it began.
            let held = shared.borrow().stores[store].log;
            exchanged(&shared, store, id, None, &held).await;
        }
        Kind::Pull => {
            let _ = pulled(&shared, store, id).await;
            says(&shared, id, "its pull");
        }
    }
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
                Kind::Post(BoardWriteMode::Online),
                Kind::Post(BoardWriteMode::RequirePull),
                Kind::Post(BoardWriteMode::Offline),
                Kind::AddsNothing,
                Kind::Sync,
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
