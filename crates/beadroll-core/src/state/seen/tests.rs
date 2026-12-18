use std::collections::{BTreeMap, BTreeSet, HashMap};

use crate::id::EventId;
use crate::journal::{Journal, JournalOrder};
use crate::json::Value;
use crate::order::{causal_order, effective_deps};
use crate::projection::tests::Rng;
use crate::replay::replay;
use crate::testing::comment;

const REPLICAS: [&str; 4] = ["0000aa", "0000bb", "0000cc", "0000dd"];

fn id(n: usize, millis: u64) -> String {
    beadroll_test_support::events::id_at(millis, n as u64)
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
        let value = comment(&name, REPLICAS[replica], &deps, "x");
        if attempt {
            attempts.push((replica, value));
        } else {
            segments[replica].push(value);
        }
        if rng.chance(2) {
            attempts.push((replica, comment(&name, REPLICAS[replica], &deps, "y")));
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
        let value = comment(&name, replica, &heads, "x");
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

fn round_trip_projection(
    projection: &crate::projection::Projection,
    texts: &mut Vec<u8>,
) -> crate::projection::Projection {
    let (encoded, _) = projection.encode(texts.len() as u64);
    texts.extend_from_slice(&encoded.texts);
    crate::projection::Projection::decode(encoded).unwrap()
}

fn extend_with_texts(
    projection: crate::projection::Projection,
    texts: &[u8],
    record: crate::projection::Record,
) -> crate::projection::Projection {
    let mut ext = projection.prepare_extension(vec![record]);
    for (uid, place) in ext.wanted_texts().to_vec() {
        let slice = place.bytes_in(texts).unwrap();
        ext.read_texts(uid, place, slice).unwrap();
    }
    let crate::projection::Extended::Applied(applied) = ext.apply().unwrap() else {
        panic!("sequential extension declined")
    };
    *applied
}

fn event_value(id: &str, replica: &str, deps: &[&str], issue: &str, op: &str, data: &str) -> Value {
    let deps: Vec<String> = deps.iter().map(|dep| format!("\"{dep}\"")).collect();
    let line = format!(
        r#"{{"v":1,"id":"{id}","replica":"{replica}","deps":[{}],"op":"{op}","issue":"{issue}","data":{data}}}"#,
        deps.join(",")
    );
    crate::json::parse(line.as_bytes()).unwrap().value
}

#[test]
fn typed_chain_ids_positions_and_cause_indices_round_trip_through_projection_and_extension() {
    use crate::projection::{Record, project};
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

    let [e0, e1, e2, e3] = [0, 1, 2, 3].map(|n| id(n, 1_700_000_000_000 + n as u64));
    let mut journal = Journal::new();
    journal.add(
        event_value(
            &e0,
            REPLICAS[0],
            &[],
            &e0,
            "create",
            r#"{"key":"ex-1","fields":{"title":"tracked","status":"open"}}"#,
        ),
        REPLICAS[0],
        "seg",
        JournalOrder::Sequenced,
    );
    journal.add(
        event_value(
            &e1,
            REPLICAS[1],
            &[&e0],
            &e0,
            "claim",
            r#"{"mode":"online"}"#,
        ),
        REPLICAS[1],
        "att",
        JournalOrder::Attempt,
    );

    let mut texts = Vec::new();
    let decoded = round_trip_projection(&project(journal).unwrap(), &mut texts);
    let [id0, id1, id2, id3] = [&e0, &e1, &e2, &e3].map(|raw| EventId::parse(raw).unwrap());
    assert_eq!(
        decoded.state().knowledge.ancestry.place(0),
        Place::Sequenced(ChainId::from_index(0), ChainPos::from_index(0))
    );
    assert_eq!(
        decoded.state().knowledge.ancestry.place(1),
        Place::Linked(ChainId::from_index(1), ChainPos::from_index(0))
    );
    assert!(decoded.state().saw(id1, id0) && !decoded.state().saw(id0, id1));

    let set_record = |eid: &str, dep: &str, priority: i64| Record {
        value: event_value(
            eid,
            REPLICAS[0],
            &[dep],
            &e0,
            "set",
            &format!(r#"{{"fields":{{"priority":{priority}}}}}"#),
        ),
        replica: REPLICAS[0].to_owned(),
        origin: "seg".to_owned(),
        order: JournalOrder::Sequenced,
    };
    let extended = extend_with_texts(decoded, &texts, set_record(&e2, &e1, 1));
    let redecoded = round_trip_projection(&extended, &mut texts);
    let further = extend_with_texts(redecoded, &texts, set_record(&e3, &e2, 2));
    let reloaded = round_trip_projection(&further, &mut texts);
    for state in [further.state(), reloaded.state()] {
        assert_eq!(state.knowledge.events.get(&id3).unwrap().deps(), &[id2]);
        assert!(state.saw(id3, id0) && state.saw(id3, id1) && state.saw(id3, id2));
        assert!(!state.saw(id1, id3) && !state.saw(id2, id3));
    }
}

#[test]
fn chain_positions_match_the_index_across_runs_gaps_and_missing_events() {
    let events: indexmap::IndexMap<_, _> = (0..96)
        .map(|n| {
            let id = crate::id::EventId::from_u128(n);
            (
                id,
                crate::journal::Event::applied(id, Box::default(), "a".into(), None),
            )
        })
        .collect();
    for step in [1, 2, 6, 39, 101] {
        let mut cursor = super::ChainCursor::default();
        for n in (0..128)
            .map(|k| (k * step) % 103)
            .chain([0, 1, 4, 3, 5, 6, 9])
        {
            let id = crate::id::EventId::from_u128(n);
            assert_eq!(cursor.find(&events, &id), events.get_index_of(&id));
        }
    }

    // Constant stride (6) learns the stride after one adjustment, resets misses to zero, and
    // predicts every subsequent position exactly.
    let mut strided = super::ChainCursor::default();
    for k in 0..10u128 {
        let pos = (k * 6) as usize;
        let id = crate::id::EventId::from_u128(k * 6);
        assert_eq!(strided.find(&events, &id), Some(pos));
        if k == 0 {
            assert_eq!((strided.misses, strided.next), (0, 1));
        } else if k == 1 {
            assert_eq!((strided.misses, strided.next), (1, 12));
        } else {
            assert_eq!((strided.misses, strided.next), (0, pos + 6));
        }
    }

    // Four consecutive misses disable prediction permanently while still resolving via the index.
    let mut irregular = super::ChainCursor::default();
    for (step, n) in [50u128, 10, 80, 20].into_iter().enumerate() {
        let id = crate::id::EventId::from_u128(n);
        assert_eq!(irregular.find(&events, &id), Some(n as usize));
        assert_eq!(irregular.misses as usize, step + 1);
    }
    let frozen_next = irregular.next;
    for n in [0u128, 1, 95, 120] {
        let id = crate::id::EventId::from_u128(n);
        assert_eq!(irregular.find(&events, &id), events.get_index_of(&id));
        assert_eq!((irregular.misses, irregular.next), (4, frozen_next));
    }
}
