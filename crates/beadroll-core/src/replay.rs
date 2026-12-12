mod apply;
mod batch;
mod epic;

pub(crate) use batch::Batch;
pub(crate) use epic::{StepObserver, StepStage, epic_events};

use std::collections::{HashMap, HashSet};

use crate::id::EventId;
use crate::journal::{Event, Journal, Parts, Rest};
use crate::json::Value;
use crate::op::Op;
use crate::order::Order;
use crate::state::{
    ChainId, ChainPos, EventIndex, Integrity, KeySpace, Knowledge, Place, State, Target,
    actor_label, raise, reached,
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
    awaiting: bool,
}

pub(crate) fn replayed(journal: Journal) -> Result<(State, Replayed), KeySpace> {
    replay_with(journal, Event::take_rest, &mut ())
}

fn replay_with<O: StepObserver>(
    mut journal: Journal,
    operation: fn(&mut Event) -> Box<Rest>,
    observer: &mut O,
) -> Result<(State, Replayed), KeySpace> {
    let mut order = Order::of(journal.settled_view());
    let placed_heads = crate::recap::frontier_indices(journal.settled_view(), &order.ordered);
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
    for entry in invalid {
        st.integrity.push(Integrity {
            event: entry.event,
            issue: None,
            problem: entry.problem,
            origin: Some(entry.origin),
        });
    }
    let mut inert = observe(&mut st.knowledge, &order, &applying, &quarantined);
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
        apply_all(
            &mut batch,
            &knowledge,
            &order.ordered,
            &mut applying,
            &inert,
            &takeovers.superseded,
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
    let mut awaiting = false;
    for &at in ordered {
        let Some(event) = what(at) else {
            continue;
        };
        if inert.contains_key(&at) {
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
        awaiting,
    }
}

pub(super) struct ApplyStep<'a> {
    pub(super) k: &'a Knowledge,
    pub(super) at: usize,
    pub(super) event: &'a Rest,
    pub(super) inert: Option<&'a String>,
    pub(super) superseded: &'a HashSet<EventId>,
    pub(super) names: &'a Names,
}

fn apply_all<O: StepObserver>(
    batch: &mut Batch,
    k: &Knowledge,
    ordered: &[usize],
    applying: &mut [Option<Box<Rest>>],
    inert: &HashMap<usize, String>,
    superseded: &HashSet<EventId>,
    observer: &mut O,
) -> Result<(), KeySpace> {
    let names = Names::default();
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
                superseded,
                names: &names,
            },
            observer,
        )?;
    }
    Ok(())
}

fn apply_one<O: StepObserver>(
    st: &mut State,
    step: ApplyStep<'_>,
    observer: &mut O,
) -> Result<(), KeySpace> {
    let ApplyStep {
        k,
        at,
        event,
        inert,
        superseded,
        names,
    } = step;
    let Some((&id, trace)) = k.events.get_index(at) else {
        return Ok(());
    };
    observer.on_step(st, id, event, StepStage::Before);
    let uid = event.issue.as_ref();
    if let Some(reason) = inert {
        if !reason.is_empty() {
            let issue = uid.map(|to| st.target_key(to).into_owned());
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
    let actor = trace.actor();
    let who = actor_label(actor, trace.replica());
    let when = event_time(id.millis());
    let named = |key: &str| {
        (actor.and_then(|actor| actor.get(key)))
            .and_then(Value::as_str)
            .map(str::to_owned)
    };
    let key = crate::state::ThreadKey {
        machine: trace.replica().to_owned(),
        agent: named("agent"),
        thread: named("thread"),
    };
    st.last_by_thread.insert(key, id);
    st.last_by_owner
        .entry(who.clone())
        .and_modify(|prev| *prev = (*prev).max(id))
        .or_insert(id);
    let doing = apply::Doing {
        at,
        id,
        trace,
        what: event,
    };
    let applied = apply::apply_event(st, k, &doing, names, &who, &when, superseded)?;
    let target = uid.and_then(Target::id);
    if let Some(issue) = target
        .filter(|_| applied)
        .and_then(|uid| st.issues.get_mut(&uid))
    {
        if !event.imported {
            issue.stamps.updated_at = Value::from(when.as_str());
        }
        if let Some(place) = event.place.as_ref().filter(|place| place.truthy()) {
            issue.where_ = Some(std::sync::Arc::clone(place));
        }
    }
    let stage = if applied || matches!(event.op, Op::Create(_)) {
        StepStage::AfterApplied
    } else {
        StepStage::AfterIgnored
    };
    observer.on_step(st, id, event, stage);
    Ok(())
}

fn finish(st: &mut State) {
    st.settle_awaiting();
    st.issues.relabel_all();
    st.index_children();
}

fn finish_some(st: &mut State, doing: &[Box<Rest>]) {
    st.settle_awaiting();
    let mut relabelled: Vec<EventId> = (doing.iter())
        .filter(|what| relabels(&what.op))
        .filter_map(|what| what.issue.as_ref().and_then(Target::id))
        .collect();
    relabelled.sort_unstable();
    relabelled.dedup();
    for uid in relabelled {
        st.issues.relabel(&uid);
    }
    if doing.iter().any(|what| rewires(&what.op)) {
        st.index_children();
    }
}

fn relabels(op: &Op) -> bool {
    match op {
        Op::Create(_) | Op::LabelAdd(_) | Op::LabelRemove(_) | Op::LabelSet(_) => true,
        Op::Init { .. }
        | Op::Set(_)
        | Op::Claim(_)
        | Op::Release(_)
        | Op::Close(_)
        | Op::Reopen { .. }
        | Op::Delete(_)
        | Op::Comment { .. }
        | Op::DepAdd { .. }
        | Op::DepRemove { .. }
        | Op::Quarantined
        | Op::Invalid
        | Op::Unknown(_) => false,
    }
}

fn rewires(op: &Op) -> bool {
    match op {
        Op::Create(_) | Op::DepAdd { .. } | Op::DepRemove { .. } => true,
        Op::Init { .. }
        | Op::Set(_)
        | Op::Claim(_)
        | Op::Release(_)
        | Op::Close(_)
        | Op::Reopen { .. }
        | Op::Delete(_)
        | Op::Comment { .. }
        | Op::LabelAdd(_)
        | Op::LabelRemove(_)
        | Op::LabelSet(_)
        | Op::Quarantined
        | Op::Invalid
        | Op::Unknown(_) => false,
    }
}

#[cfg(test)]
pub(crate) mod tests;
