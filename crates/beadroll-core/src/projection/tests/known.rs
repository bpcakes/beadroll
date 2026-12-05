use std::collections::HashSet;

use super::super::{Extended, Projection, asked, decode_state, project, retained};
use super::hostile::{HERE, base, event, fields, id, journal, record};
use super::read_in;
use super::shown::replayed;
use crate::event::Field;
use crate::id::EventId;
use crate::journal::JournalOrder;
use crate::json::{Object, Value};
use crate::projection::parts::Compaction;
use crate::state::State;

const THERE: &str = "0000bb02";

pub(super) fn knows_alike(
    decoded: &Projection,
    projection: &Projection,
    compacted: Compaction,
) -> bool {
    let read = &decoded.state.knowledge.events;
    let held = &projection.state.knowledge.events;
    let kept = retained(projection.state(), &projection.heads, &projection.tails);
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

#[test]
fn a_state_read_alone_knows_who_wrote_what_its_conflicts_name_and_the_index_every_cause() {
    let mut records = base();
    let (theirs, ours) = (fields("theirs"), fields("ours"));
    records.push(record(
        event(4, THERE, &[3], "set", 2, theirs),
        THERE,
        JournalOrder::Sequenced,
    ));
    records.push(record(
        event(5, HERE, &[3], "set", 2, ours),
        HERE,
        JournalOrder::Sequenced,
    ));
    let projection = project(journal(&records)).unwrap();
    let (encoded, _) = projection.encode(0);
    let mut state = decode_state(&encoded.state).unwrap();
    let both: Vec<EventId> = [4, 5].map(|n| EventId::parse(&id(n)).unwrap()).into();
    assert_eq!(state.events().collect::<Vec<_>>(), both);
    assert!(knows_writers_alone(&state, &projection));
    let unloaded = state.issues().next().unwrap();
    assert_eq!(state.disputed_fields(unloaded), [Field::Title]);
    assert!(unloaded.hydrated().is_err());
    read_in(&mut state, &encoded.texts, None);
    assert!(knows_writers_alone(&state, &projection));
    let issue = |state: &State| {
        state
            .issues()
            .next()
            .map(|issue| state.conflicts(issue.hydrated().unwrap()))
    };
    let conflicts = issue(&state).unwrap();
    assert_eq!(conflicts.len(), 1);
    assert_eq!(conflicts[0].0, Field::Title);
    assert_eq!(
        format!("{conflicts:?}"),
        format!("{:?}", issue(projection.state()).unwrap())
    );
    let decoded = Projection::decode(encoded).unwrap();
    assert!(knows_alike(&decoded, &projection, Compaction::Compact));
    assert_eq!(decoded.state.knowledge.events.len(), 3);
    let causes = |n| (decoded.state.knowledge.events.get(&both[n])).map(|event| event.deps());
    let three = EventId::parse(&id(3)).unwrap();
    assert_eq!(causes(0), Some(&[three][..]));
    assert_eq!(causes(1), Some(&[three][..]));
}

#[test]
fn a_state_read_alone_knows_who_wrote_a_long_field_whose_texts_were_not_read_in() {
    let mut records = base();
    for (n, folder, design) in [(4, THERE, "theirs"), (5, HERE, "ours")] {
        let mut set = Object::new();
        set.insert("design".into(), Value::from(design));
        let mut data = Object::new();
        data.insert("fields".into(), Value::from(set));
        records.push(record(
            event(n, folder, &[3], "set", 2, data),
            folder,
            JournalOrder::Sequenced,
        ));
    }
    let (encoded, _) = project(journal(&records)).unwrap().encode(0);
    let mut file = encoded.texts.clone();
    let retitle = record(
        event(6, HERE, &[4, 5], "set", 2, fields("t")),
        HERE,
        JournalOrder::Sequenced,
    );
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
    let both: Vec<EventId> = [4, 5].map(|n| EventId::parse(&id(n)).unwrap()).into();
    assert_eq!(state.events().collect::<Vec<_>>(), both);
    let issue = |state: &State| {
        state
            .issues()
            .next()
            .map(|issue| state.conflicts(issue.hydrated().unwrap()))
    };
    let conflicts = issue(&state).unwrap();
    assert_eq!(conflicts.len(), 1);
    assert_eq!(conflicts[0].0, Field::Design);
    let by: Vec<&str> = conflicts[0].1.iter().map(|each| each.by.as_str()).collect();
    assert!(by.iter().all(|by| !by.is_empty()), "{by:?}");
    let replayed = replayed(&records);
    assert_eq!(
        format!("{conflicts:?}"),
        format!("{:?}", issue(&replayed).unwrap())
    );
}
