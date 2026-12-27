mod activity;
mod apply;
mod batch;
mod epic;
mod partition;
mod reclaim;
pub use partition::Group;
pub(crate) use partition::Schedule;

pub(crate) use batch::Batch;
pub(crate) use epic::{StepObserver, StepStage, epic_events};

use std::collections::{HashMap, HashSet};

use crate::id::EventId;
use crate::journal::{Event, Journal, Parts, Rest};
use crate::op::Op;
use crate::order::Order;
use crate::state::{
    ChainId, ChainPos, EventIndex, Integrity, KeySpace, Knowledge, Place, State, raise, reached,
};
use crate::time::event_time;

pub(crate) use apply::Names;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Contents {
    Unique,
    Doubled,
}

pub fn replay(journal: Journal) -> Result<State, KeySpace> {
    Ok(replay_with(journal, Event::take_rest, &mut ())?.0)
}

pub(crate) fn replay_snapshot(journal: &Journal) -> Result<State, KeySpace> {
    Ok(replay_with(
        journal.clone(),
        |event| Box::new(event.rest().clone()),
        &mut (),
    )?
    .0)
}

pub(crate) struct Replayed {
    pub(crate) superseded: HashSet<EventId>,
    pub(crate) unsettled: bool,
}

struct Takeovers {
    superseded: HashSet<EventId>,
    reclaims: HashMap<EventId, EventId>,
    awaiting: bool,
}

pub(crate) fn replayed(
    mut journal: Journal,
    schedule: Schedule,
) -> Result<(State, Replayed, Vec<EventId>), KeySpace> {
    let settled = journal.settled_view();
    let (order, placed_heads) = Order::with_frontier(settled);
    let heads = if order.shared_frontier(settled) {
        placed_heads.clone()
    } else {
        settled.frontier()
    };
    let (state, details) = replay_ordered(
        journal,
        order,
        placed_heads,
        Event::take_rest,
        &mut (),
        Some(schedule),
    )?;
    Ok((state, details, heads))
}

fn replay_with<O: StepObserver>(
    mut journal: Journal,
    operation: fn(&mut Event) -> Box<Rest>,
    observer: &mut O,
) -> Result<(State, Replayed), KeySpace> {
    let (order, placed_heads) = Order::with_frontier(journal.settled_view());
    replay_ordered(journal, order, placed_heads, operation, observer, None)
}

fn replay_ordered<O: StepObserver>(
    journal: Journal,
    mut order: Order,
    placed_heads: Vec<EventId>,
    operation: fn(&mut Event) -> Box<Rest>,
    observer: &mut O,
    schedule: Option<Schedule>,
) -> Result<(State, Replayed), KeySpace> {
    let Parts {
        mut events,
        order: chains,
        quarantined,
        invalid,
    } = journal.into_parts();
    let mut applying: Vec<Option<Box<Rest>>> = (events.values_mut())
        .map(|event| Some(operation(event)))
        .collect();
    let placeholder = |at: usize| {
        applying
            .get(at)
            .and_then(Option::as_deref)
            .is_some_and(|what| matches!(what.op, Op::Quarantined | Op::Invalid))
    };
    let mut st = State::new(Knowledge::new(events, &chains, placeholder));
    drop(chains);
    st.pending = (order.pending.iter())
        .filter_map(|at| st.knowledge.events.get_index(*at))
        .map(|(id, _)| *id)
        .collect();
    st.placed_heads = placed_heads;
    st.integrity
        .extend(invalid.into_iter().map(|entry| Integrity {
            event: entry.event,
            issue: None,
            problem: entry.problem,
            origin: Some(entry.origin),
        }));
    let mut inert = observe(&mut st.knowledge, &order, &applying, &quarantined);
    // Even when a broken chain suppresses its diagnostic, a placeholder cannot confirm a write.
    st.unapplied.extend(quarantined);
    order.forget_causes();
    let knowledge = std::mem::take(&mut st.knowledge);
    let count = i128::try_from(applying.len()).unwrap_or(i128::MAX);
    let may_exhaust = applying.iter().flatten().any(|event| {
        matches!(&event.op, Op::Claim(claiming) if claiming.generation.as_ref().is_some_and(|g|
            g.number().as_i128().checked_add(count).is_none()))
    });
    let saved = may_exhaust.then(|| (st.clone(), applying.clone()));
    let mut batch = Batch::new(st);
    let mut awaiting = false;
    let takeovers = loop {
        let takeovers = settle_takeovers(&knowledge, &order.ordered, &applying, &mut inert);
        awaiting |= takeovers.awaiting;
        if let Some(schedule) = schedule
            && saved.is_none()
            && inert.is_empty()
            && let Some(result) =
                partition::attempt(schedule, &knowledge, &order.ordered, &applying, &takeovers)
        {
            #[cfg(test)]
            partition::record_install();
            batch.install(result);
            break takeovers;
        }
        apply_all(
            &mut batch,
            &knowledge,
            &order.ordered,
            &mut applying,
            &inert,
            &takeovers,
            observer,
        )?;
        let Some((initial, events)) = &saved else {
            break takeovers;
        };
        let mut refused = false;
        // Only failures from this pass can invalidate a takeover.
        for entry in batch.integrity().iter().skip(initial.integrity.len()) {
            if entry.problem != apply::CLAIM_GENERATION_EXHAUSTED {
                continue;
            }
            let at = entry
                .event
                .and_then(|id| knowledge.events.get_index_of(&id));
            let Some(at) = at.filter(|at| !inert.contains_key(at)) else {
                continue;
            };
            if events.get(at).and_then(Option::as_deref).is_some_and(|event| {
                matches!(&event.op, Op::Claim(claiming) if claiming.takeover_of().is_some())
            }) {
                inert.insert(at, entry.problem.clone());
                refused = true;
            }
        }
        if !refused {
            break takeovers;
        }
        observer.reset();
        batch = Batch::new(initial.clone());
        applying = events.clone();
    };
    drop((applying, saved));
    let mut st = batch.finish(knowledge);
    st.knowledge_scope = crate::state::KnowledgeScope::Full;
    let replayed = Replayed {
        superseded: takeovers.superseded,
        unsettled: awaiting || order.loose,
    };
    Ok((st, replayed))
}

fn observe(
    k: &mut Knowledge,
    order: &Order,
    applying: &[Option<Box<Rest>>],
    quarantined: &HashSet<EventId>,
) -> HashMap<usize, String> {
    let mut inert = HashMap::new();
    let mut room = Room::default();
    for &at in &order.ordered {
        let Some(id) = k.events.get_index(at).map(|(id, _)| *id) else {
            continue;
        };
        let Some(what) = applying.get(at).and_then(Option::as_deref) else {
            continue;
        };
        let doubled = quarantined.contains(&id);
        if let Some(reason) = observe_one(
            k,
            at,
            order.causes(at),
            what,
            if doubled {
                Contents::Doubled
            } else {
                Contents::Unique
            },
            &mut room,
        ) {
            inert.insert(at, reason);
        }
    }
    inert
}

#[derive(Default)]
pub(crate) struct Room {
    clock: Vec<(ChainId, ChainPos)>,
    spare: Vec<(ChainId, ChainPos)>,
}

pub(crate) fn observe_one(
    k: &mut Knowledge,
    at: usize,
    causes: &[EventIndex],
    what: &Rest,
    doubled: Contents,
    room: &mut Room,
) -> Option<String> {
    let Knowledge {
        events,
        replicas,
        applicable,
        ancestry,
        chain_breaks,
    } = k;
    let replica = events.get_index(at).map(|(_, event)| event.replica())?;
    let Room { clock, spare } = room;
    ancestry.gather(causes, clock, spare);
    if let Place::Sequenced(chain, number) = ancestry.place(at) {
        let positions = applicable
            .get(chain.index())
            .map(Vec::as_slice)
            .unwrap_or_default();
        let before = positions.partition_point(|position| *position < number);
        let broke = (before.checked_sub(1))
            .and_then(|before| positions.get(before))
            .is_some_and(|&predecessor| {
                reached(clock, chain).is_none_or(|seen| seen < predecessor)
            });
        if broke {
            let name = replicas.get(chain.index()).cloned().unwrap_or_default();
            chain_breaks
                .entry(name.clone())
                .or_default()
                .push(number.index());
            ancestry.record(at, clock, causes, replica);
            return (!matches!(what.op, Op::Quarantined | Op::Invalid)).then(|| {
                format!(
                    "journal chain broken at position {number} of machine {name} (copied machine identity?)"
                )
            });
        }
        raise(clock, chain, number);
    }
    ancestry.record(at, clock, causes, replica);
    if doubled == Contents::Doubled {
        Some("one event id with different contents".to_owned())
    } else if matches!(what.op, Op::Invalid) {
        Some(String::new())
    } else {
        what.flaw().map(str::to_owned)
    }
}

fn settle_takeovers(
    k: &Knowledge,
    ordered: &[usize],
    applying: &[Option<Box<Rest>>],
    inert: &mut HashMap<usize, String>,
) -> Takeovers {
    let what = |at: usize| applying.get(at).and_then(Option::as_deref);
    let mut superseded = HashSet::new();
    let mut reclaims = HashMap::new();
    let mut awaiting = false;
    for &at in ordered {
        let Some(event) = what(at) else {
            continue;
        };
        if inert.contains_key(&at) {
            continue;
        }
        if let Op::Release(ending) = &event.op {
            if let Some((takeover, prior)) = reclaim::pair(k, at, event, ending, what) {
                reclaims.insert(takeover, prior);
            }
            continue;
        }
        let Op::Claim(claiming) = &event.op else {
            continue;
        };
        let Some(takeover) = claiming.takeover_of() else {
            continue;
        };
        let named = takeover.id();
        awaiting |= named.is_some_and(|named| !k.events.contains_key(&named));
        struct PriorClaim<'a> {
            index: usize,
            id: EventId,
            event: &'a Rest,
        }
        let previous = named.and_then(|p| {
            let (index, id, _) = k.events.get_full(&p)?;
            Some(PriorClaim {
                index,
                id: *id,
                event: what(index)?,
            })
        });
        let refused = match previous {
            Some(PriorClaim {
                index: before,
                id: previous,
                event: earlier,
            }) if matches!(earlier.op, Op::Claim(_)) && earlier.issue == event.issue => {
                if !k.saw_at(at, previous) {
                    Some("takeover of a claim its writer had not seen")
                } else {
                    if !claiming.provisional() && !inert.contains_key(&before) {
                        superseded.insert(previous);
                    }
                    None
                }
            }
            _ => Some("takeover names a claim that is not a claim on this issue"),
        };
        if let Some(reason) = refused {
            inert.insert(at, reason.to_owned());
        }
    }
    Takeovers {
        superseded,
        reclaims,
        awaiting,
    }
}

pub(super) struct ApplyStep<'k, 'a> {
    pub(super) k: &'k Knowledge,
    pub(super) at: usize,
    pub(super) event: &'a Rest,
    pub(super) inert: Option<&'a String>,
    pub(super) superseded: &'a HashSet<EventId>,
    pub(super) reclaims: Option<&'a HashMap<EventId, EventId>>,
    pub(super) names: &'a Names,
}

fn apply_all<O: StepObserver>(
    batch: &mut Batch,
    k: &Knowledge,
    ordered: &[usize],
    applying: &mut [Option<Box<Rest>>],
    inert: &HashMap<usize, String>,
    takeovers: &Takeovers,
    observer: &mut O,
) -> Result<(), KeySpace> {
    let names = Names::default();
    let mut activity = activity::Activity::default();
    for &at in ordered {
        let Some(event) = applying.get_mut(at).and_then(Option::take) else {
            continue;
        };
        batch.apply_observed(
            ApplyStep {
                k,
                at,
                event: &event,
                inert: inert.get(&at),
                superseded: &takeovers.superseded,
                reclaims: Some(&takeovers.reclaims),
                names: &names,
            },
            observer,
            &mut activity,
        )?;
    }
    Ok(())
}

fn apply_one<'k, O: StepObserver>(
    st: &mut State,
    activity: &mut activity::Activity<'k>,
    step: ApplyStep<'k, '_>,
    observer: &mut O,
) -> Result<(), KeySpace> {
    let ApplyStep {
        k,
        at,
        event,
        inert,
        superseded,
        reclaims,
        names,
    } = step;
    let Some((&id, trace)) = k.events.get_index(at) else {
        return Ok(());
    };
    observer.on_step(st, id, event, StepStage::Before);
    if let Some(reason) = inert {
        st.unapplied.insert(id);
        if !reason.is_empty() {
            let issue = event
                .issue
                .as_ref()
                .map(|to| st.target_key(to).into_owned());
            st.integrity.push(Integrity {
                event: Some(id),
                issue,
                problem: reason.clone(),
                origin: None,
            });
        }
        observer.on_step(st, id, event, StepStage::AfterIgnored);
        return Ok(());
    }
    let who = activity.record(st, trace, id, k.ancestry.place(at));
    let when = event_time(id.millis());
    let doing = apply::Doing {
        at,
        id,
        trace,
        what: event,
        reclaims,
    };
    let applied = apply::apply_event(st, k, &doing, names, who, when, superseded)?;
    let stage = if applied || matches!(event.op, Op::Create(_)) {
        StepStage::AfterApplied
    } else {
        // Init sets tracker metadata without applying an issue edit.
        if !matches!(event.op, Op::Init { .. }) {
            st.unapplied.insert(id);
        }
        StepStage::AfterIgnored
    };
    observer.on_step(st, id, event, stage);
    Ok(())
}

fn finish(st: &mut State) {
    st.settle_awaiting();
    st.index_children();
}

fn finish_some(st: &mut State, doing: &[Box<Rest>]) {
    st.settle_awaiting();
    let reindex = doing.iter().any(|what| match &what.op {
        Op::Create(_) | Op::DepAdd { .. } | Op::DepRemove { .. } => true,
        Op::LabelAdd(_)
        | Op::LabelRemove(_)
        | Op::LabelSet(_)
        | Op::Init { .. }
        | Op::Set(_)
        | Op::Claim(_)
        | Op::Release(_)
        | Op::Close(_)
        | Op::Reopen { .. }
        | Op::Delete(_)
        | Op::Comment { .. }
        | Op::Quarantined
        | Op::Invalid
        | Op::Unknown(_) => false,
    });
    if reindex {
        st.index_children();
    }
}

#[cfg(test)]
pub(crate) mod tests;
