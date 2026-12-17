use std::collections::HashSet;

use super::super::{Extended, Projection, Record, asked, decode_state, project, retained};
use super::fixture::{HERE, THERE, at, base, event_id, fields, journal};
use super::read_in;
use super::shown::replayed;
use crate::event::Field;
use crate::id::EventId;
use crate::json::Fields;
use crate::projection::parts::Compaction;
use crate::state::State;

pub(super) fn knows_alike(
    decoded: &Projection,
    projection: &Projection,
    compacted: Compaction,
) -> bool {
    let read = &decoded.state.knowledge.events;
    let held = &projection.state.knowledge.events;
    let kept: HashSet<_> =
        retained(projection.state(), &projection.heads, &projection.tails).collect();
    let order = held
        .keys()
        .filter(|id| compacted != Compaction::Compact || kept.contains(*id));
    read.keys().eq(order)
        && (read.iter()).all(|(id, event)| {
            held.get(id).is_some_and(|was| {
                event.deps() == was.deps()
                    && event.replica() == was.replica()
                    && event.actor() == was.actor()
            })
        })
}

pub(super) fn knows_writers_alone(state: &State, projection: &Projection) -> bool {
    let writers: HashSet<EventId> = (asked(projection.state()).into_iter())
        .filter(|id| projection.state().holds(*id))
        .collect();
    state.events().collect::<HashSet<_>>() == writers
        && (state.knowledge.events.iter()).all(|(id, event)| {
            event.deps().is_empty() && state.who(*id) == projection.state().who(*id)
        })
}

fn concurrent_sets(field: &str) -> Vec<Record> {
    let mut records = base();
    for (n, machine, value) in [(4, THERE, "theirs"), (5, HERE, "ours")] {
        let data = Fields::new().with("fields", Fields::new().with(field, value));
        records.push(at(n, machine, &[3], "set", 2, data.into_object()));
    }
    records
}

#[test]
fn the_create_is_named_once_alongside_later_field_writers() {
    let projection = project(journal(&concurrent_sets("design"))).unwrap();
    let decoded = Projection::decode(projection.encode(0).0).unwrap();
    for state in [projection.state(), decoded.state()] {
        let mut named: Vec<_> = super::super::names(state).collect();
        named.sort_unstable();
        assert_eq!(named, [2, 3, 4, 5].map(event_id));
    }
}

fn assert_conflict(state: &State, expected: &State, field: Field) {
    let first = |state: &State| state.conflicts(state.issues().next().unwrap().hydrated().unwrap());
    let conflicts = first(state);
    assert_eq!(conflicts, first(expected));
    let [(disputed, alternatives)] = conflicts.as_slice() else {
        panic!("one conflict expected, got {conflicts:?}");
    };
    assert_eq!(*disputed, field);
    assert!(
        alternatives.iter().all(|each| !each.by.is_empty()),
        "{alternatives:?}"
    );
}

#[test]
fn a_state_read_alone_knows_who_wrote_what_its_conflicts_name_and_the_index_every_cause() {
    let records = concurrent_sets("title");
    let projection = project(journal(&records)).unwrap();
    let (encoded, _) = projection.encode(0);
    let mut state = decode_state(&encoded.state).unwrap();
    let both = [4, 5].map(event_id);
    assert_eq!(state.events().collect::<Vec<_>>(), both);
    assert!(knows_writers_alone(&state, &projection));
    let unloaded = state.issues().next().unwrap();
    assert_eq!(state.disputed_fields(unloaded), [Field::Title]);
    assert!(unloaded.hydrated().is_err());
    read_in(&mut state, &encoded.texts, None);
    assert!(knows_writers_alone(&state, &projection));
    assert_conflict(&state, projection.state(), Field::Title);
    let decoded = Projection::decode(encoded).unwrap();
    assert!(knows_alike(&decoded, &projection, Compaction::Compact));
    assert_eq!(decoded.state.knowledge.events.len(), 3);
    let causes = |n| (decoded.state.knowledge.events.get(&both[n])).map(|event| event.deps());
    let three = event_id(3);
    assert_eq!(causes(0), Some(&[three][..]));
    assert_eq!(causes(1), Some(&[three][..]));
}

#[test]
fn a_state_read_alone_knows_who_wrote_a_long_field_whose_texts_were_not_read_in() {
    let mut records = concurrent_sets("design");
    let (encoded, _) = project(journal(&records)).unwrap().encode(0);
    let mut file = encoded.texts.clone();
    let retitle = at(6, HERE, &[4, 5], "set", 2, fields("t"));
    records.push(retitle.clone());
    let read = Projection::decode(encoded).unwrap();
    let Extended::Applied(extended) = read.extend(vec![retitle]).unwrap() else {
        panic!("a title set needs no texts");
    };
    assert!(extended.state().issues().all(|issue| !issue.texts().here()));
    let (encoded, _) = extended.encode(file.len() as u64);
    file.extend_from_slice(&encoded.texts);
    let mut state = decode_state(&encoded.state).unwrap();
    read_in(&mut state, &file, None);
    let both = [4, 5].map(event_id);
    assert_eq!(state.events().collect::<Vec<_>>(), both);
    assert_conflict(&state, &replayed(&records), Field::Design);
}
