use super::Activity;
use crate::journal::{Event, Journal, JournalOrder};
use crate::json::{Fields, Value};
use crate::state::{ChainId, ChainPos, Knowledge, Place, State, ThreadKey, actor_of};
use crate::testing::{comment, ordered_event_id};

fn reference(st: &mut State, trace: &Event) -> String {
    let named = |key| trace.actor()?.get(key)?.as_str().map(str::to_owned);
    let key = ThreadKey {
        machine: trace.replica().to_owned(),
        agent: named("agent"),
        thread: named("thread"),
    };
    st.last_by_thread.insert(key, trace.id());
    let owner = actor_of(trace);
    st.last_by_owner
        .entry(owner.clone())
        .and_modify(|previous| *previous = (*previous).max(trace.id()))
        .or_insert(trace.id());
    owner
}

fn actor(n: usize) -> Option<Value> {
    let fields = Fields::new().with("agent", "agent");
    let actor = match n {
        0 => return None,
        1 => fields.with("thread", "same").with("name", "one"),
        2 => fields.with("thread", "same").with("name", "two"),
        3 => fields.with("thread", "other").with("name", "one"),
        4 => fields.with("name", "one"),
        _ => fields.with("thread", format!("worker-{n}")),
    };
    Some(actor.into_value())
}

#[test]
fn actor_slots_match_ordered_maps_after_every_event_and_replacement() {
    let mut journal = Journal::new();
    let mut places = Vec::new();
    let mut sequence = 0;
    for author in (0..96).chain(0..5) {
        for machine in [0, 1, 0, 8, 0, 8] {
            let replica = format!("{machine:08x}");
            for _ in 0..2 {
                let id = ordered_event_id(2_000 - sequence);
                let mut value = comment(&id.to_string(), &replica, &[] as &[String], "note");
                if let (Value::Object(fields), Some(who)) = (&mut value, actor(author)) {
                    fields.insert("actor".into(), who);
                }
                journal.add(value, &replica, "segment", JournalOrder::Sequenced);
                let chain = ChainId::from_index(machine);
                let position = ChainPos::from_index(sequence);
                let place = match sequence % 3 {
                    0 => Place::Sequenced(chain, position),
                    1 => Place::Linked(chain, position),
                    _ => Place::Nowhere,
                };
                places.push((id, place));
                sequence += 1;
            }
        }
    }
    let settled = journal.settled_view();
    assert!(settled.invalid().is_empty());
    let mut actual = State::new(Knowledge::default());
    let mut expected = State::new(Knowledge::default());
    for batch in places.chunks(193) {
        let mut activity = Activity::default();
        for &(id, place) in batch {
            let event = settled.event(id).unwrap();
            assert_eq!(
                activity.record(&mut actual, event, id, place),
                reference(&mut expected, event)
            );
            assert!(actual.last_by_thread.iter().eq(&expected.last_by_thread));
            assert!(actual.last_by_owner.iter().eq(&expected.last_by_owner));
        }
    }
}
