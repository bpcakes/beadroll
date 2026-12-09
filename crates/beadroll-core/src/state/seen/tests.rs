use std::collections::{BTreeMap, BTreeSet, HashMap};

use crate::id::EventId;
use crate::journal::{Journal, JournalOrder};
use crate::json::{Object, Value};
use crate::order::{causal_order, effective_deps};
use crate::projection::tests::Rng;
use crate::replay::replay;

const REPLICAS: [&str; 4] = ["0000aa", "0000bb", "0000cc", "0000dd"];

fn id(n: usize, millis: u64) -> String {
    beadroll_test_support::events::id_at(millis, n as u64)
}

fn event(id: &str, replica: &str, deps: &[String], text: &str) -> Value {
    let mut data = Object::new();
    data.insert("text".into(), Value::from(text));
    let mut event = Object::new();
    event.insert("v".into(), Value::from(1));
    event.insert("id".into(), Value::from(id));
    event.insert("replica".into(), Value::from(replica));
    let deps = deps.iter().map(|d| Value::from(d.as_str())).collect();
    event.insert("deps".into(), Value::Array(deps));
    event.insert("op".into(), Value::from("comment"));
    event.insert("issue".into(), Value::from(id));
    event.insert("data".into(), Value::from(data));
    Value::from(event)
}

fn history(rng: &mut Rng, count: usize) -> (Journal, Vec<EventId>) {
    let mut ids: Vec<String> = Vec::new();
    let mut last: Vec<Option<usize>> = vec![None; REPLICAS.len()];
    let mut segments: Vec<Vec<Value>> = vec![Vec::new(); REPLICAS.len()];
    let mut attempts: Vec<(usize, Value)> = Vec::new();
    let mut missing = Vec::new();
    for n in 0..count {
        let replica = rng.below(REPLICAS.len());
        let attempt = rng.chance(50);
        let mut deps = Vec::new();
        if let Some(previous) = last.get(replica).copied().flatten()
            && rng.chance(if attempt { 40 } else { 95 })
        {
            deps.push(ids[previous].clone());
        }
        for _ in 0..rng.below(3) {
            if !ids.is_empty() {
                deps.push(ids[rng.below(ids.len())].clone());
            }
        }
        if rng.chance(2) {
            let nobody = id(count + n, 1_700_000_000_000 + rng.below(50_000) as u64);
            missing.push(EventId::parse(&nobody).unwrap());
            deps.push(nobody);
        }
        let name = id(n, 1_700_000_000_000 + rng.below(50_000) as u64);
        let value = event(&name, REPLICAS[replica], &deps, "x");
        if attempt {
            attempts.push((replica, value));
        } else {
            segments[replica].push(value);
        }
        if rng.chance(2) {
            attempts.push((replica, event(&name, REPLICAS[replica], &deps, "y")));
        }
        ids.push(name);
        last[replica] = Some(n);
    }
    let mut journal = Journal::new();
    for (replica, events) in segments.into_iter().enumerate() {
        for value in events {
            journal.add(value, REPLICAS[replica], "segment", JournalOrder::Sequenced);
        }
    }
    for (replica, value) in attempts {
        journal.add(value, REPLICAS[replica], "attempt", JournalOrder::Attempt);
    }
    journal.settle();
    (journal, missing)
}

fn bitset_saw(journal: &Journal) -> impl Fn(EventId, EventId) -> bool + '_ {
    let (ordered, _) = causal_order(journal.settled().unwrap());
    let mut seq: HashMap<EventId, (usize, usize)> = HashMap::new();
    let mut applicable: Vec<Vec<usize>> = Vec::new();
    for (replica, ids) in journal.order().values().enumerate() {
        let placeholder = |id: &EventId| {
            journal
                .event(*id)
                .is_none_or(|e| matches!(e.op_name(), "quarantined" | "invalid"))
        };
        applicable.push(
            ids.iter()
                .enumerate()
                .filter(|(_, id)| !placeholder(id))
                .map(|(n, _)| n)
                .collect(),
        );
        for (number, id) in ids.iter().enumerate() {
            seq.insert(*id, (replica, number));
        }
    }
    let mut seen: HashMap<EventId, BTreeMap<usize, i64>> = HashMap::new();
    let mut anc: HashMap<EventId, BTreeSet<EventId>> = HashMap::new();
    for id in ordered {
        let (mut sees, mut past) = (BTreeMap::new(), BTreeSet::new());
        for dep in effective_deps(journal.settled().unwrap(), id).unwrap() {
            let Some(theirs) = seen.get(&dep) else {
                continue;
            };
            for (replica, number) in theirs {
                let mine = sees.entry(*replica).or_insert(*number);
                *mine = (*mine).max(*number);
            }
            past.extend(anc[&dep].iter().copied());
            if !seq.contains_key(&dep) {
                past.insert(dep);
            }
        }
        anc.insert(id, past);
        if let Some(&(replica, number)) = seq.get(&id) {
            let positions = &applicable[replica];
            let at = positions.partition_point(|p| *p < number);
            let predecessor = at
                .checked_sub(1)
                .map_or(-1, |before| positions[before] as i64);
            if sees.get(&replica).copied().unwrap_or(-1) < predecessor {
                seen.insert(id, sees);
                continue;
            }
            let mine = sees.entry(replica).or_insert(-1);
            *mine = (*mine).max(number as i64);
        }
        seen.insert(id, sees);
    }
    move |event, other| {
        if journal
            .event(event)
            .is_some_and(|e| e.deps().contains(&other))
        {
            return true;
        }
        if let Some(&(replica, number)) = seq.get(&other) {
            let sees = seen.get(&event).and_then(|s| s.get(&replica)).copied();
            return sees.unwrap_or(-1) >= number as i64;
        }
        anc.get(&event).is_some_and(|past| past.contains(&other))
    }
}

#[test]
fn every_answer_is_the_bitsets_answer_on_hostile_histories() {
    let mut rng = Rng::new(20_261_010);
    let mut wider = 0;
    for _ in 0..24 {
        let count = 50 + rng.below(250);
        let (journal, missing) = history(&mut rng, count);
        let mut settled = journal.clone();
        settled.settle();
        let st = replay(journal).unwrap();
        let expected = bitset_saw(&settled);
        let ids: Vec<EventId> = st.events().chain(missing).collect();
        for &a in &ids {
            for &b in &ids {
                assert_eq!(st.saw(a, b), expected(a, b), "{a} saw {b}");
            }
        }
        let chains = st.knowledge.ancestry.lengths.len();
        if chains > REPLICAS.len() {
            wider += 1;
        }
    }
    assert!(
        wider > 12,
        "{wider} of 24 histories needed more chains than machines"
    );
}

#[test]
fn a_valid_history_needs_a_chain_per_machine_that_writes_attempts() {
    let mut journal = Journal::new();
    let mut heads: Vec<String> = Vec::new();
    for n in 0..600 {
        let replica = REPLICAS[n % REPLICAS.len()];
        let name = id(n, 1_700_000_000_000 + n as u64);
        let value = event(&name, replica, &heads, "x");
        journal.add(
            value,
            replica,
            "f",
            if n % 3 != 0 {
                JournalOrder::Sequenced
            } else {
                JournalOrder::Attempt
            },
        );
        heads = vec![name];
    }
    let st = replay(journal).unwrap();
    assert!(st.integrity().is_empty());
    assert!(st.knowledge.ancestry.lengths.len() <= REPLICAS.len());
    let first = EventId::parse(&id(1, 1_700_000_000_001)).unwrap();
    let last = EventId::parse(&id(599, 1_700_000_000_599)).unwrap();
    assert!(st.saw(last, first));
    assert!(!st.saw(first, last));
}

#[test]
fn typed_chain_ids_positions_and_cause_indices_round_trip_through_projection_and_extension() {
    use crate::projection::{Extended, Projection, Record, project};
    use crate::state::{ChainId, ChainPos, Place, raise, reached};

    let mut clock = Vec::new();
    let (chain_a, chain_b) = (ChainId::from_index(1), ChainId::from_index(3));
    let (pos_low, pos_high) = (ChainPos::from_index(2), ChainPos::from_index(7));
    raise(&mut clock, chain_b, pos_low);
    raise(&mut clock, chain_a, pos_high);
    raise(&mut clock, chain_b, pos_high);
    assert_eq!(reached(&clock, chain_a), Some(pos_high));
    assert_eq!(reached(&clock, chain_b), Some(pos_high));
    assert_eq!(reached(&clock, ChainId::from_index(2)), None);

    let e0 = id(0, 1_700_000_000_000);
    let e1 = id(1, 1_700_000_000_001);
    let e2 = id(2, 1_700_000_000_002);
    let mut journal = Journal::new();
    journal.add(
        event(&e0, REPLICAS[0], &[], "a"),
        REPLICAS[0],
        "seg",
        JournalOrder::Sequenced,
    );
    journal.add(
        event(&e1, REPLICAS[1], std::slice::from_ref(&e0), "b"),
        REPLICAS[1],
        "att",
        JournalOrder::Attempt,
    );
    let projected = project(journal).unwrap();
    let (encoded, _) = projected.encode(0);
    let decoded = Projection::decode(encoded).unwrap();
    let id0 = EventId::parse(&e0).unwrap();
    let id1 = EventId::parse(&e1).unwrap();
    assert_eq!(
        decoded.state().knowledge.ancestry.place(0),
        Place::Sequenced(ChainId::from_index(0), ChainPos::from_index(0))
    );
    assert_eq!(
        decoded.state().knowledge.ancestry.place(1),
        Place::Linked(ChainId::from_index(1), ChainPos::from_index(0))
    );
    assert!(decoded.state().saw(id1, id0));

    let Extended::Applied(extended) = decoded
        .prepare_extension(vec![Record {
            value: event(&e2, REPLICAS[0], std::slice::from_ref(&e1), "c"),
            replica: REPLICAS[0].to_owned(),
            origin: "seg".to_owned(),
            order: JournalOrder::Sequenced,
        }])
        .apply()
        .unwrap()
    else {
        panic!("sequential extension after attempt")
    };
    let id2 = EventId::parse(&e2).unwrap();
    assert!(extended.state().saw(id2, id0));
    assert!(extended.state().saw(id2, id1));
}
