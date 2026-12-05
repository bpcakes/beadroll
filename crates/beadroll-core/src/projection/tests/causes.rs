use super::super::project;
use super::awaiting::{THERE, at};
use super::hostile::{HERE, base, event, id, journal, record};
use crate::id::EventId;
use crate::journal::JournalOrder;
use crate::json::{Object, Value};

fn event_id(n: u128) -> EventId {
    EventId::parse(&id(n)).expect("an id")
}

fn comment(text: &str) -> Object {
    let mut data = Object::new();
    data.insert("text".into(), Value::from(text));
    data
}

#[test]
fn a_placeholder_last_in_the_journal_is_not_built_on() {
    let mut records = base();
    let mut malformed = event(4, HERE, &[4], "set", 2, Object::new());
    if let Value::Object(members) = &mut malformed {
        members.insert("op".into(), Value::from(7));
    }
    records.push(record(malformed, HERE, JournalOrder::Sequenced));
    let projection = project(journal(&records)).expect("a projection");
    let causes = projection.causes_for(HERE);
    assert_eq!(causes.ids, vec![event_id(3)], "{causes:?}");
    assert_eq!(causes.predecessor, None, "{causes:?}");
    assert!(!causes.waits, "{causes:?}");
}

#[test]
fn a_last_event_a_released_head_names_without_reaching_is_built_on() {
    let mut records = base();
    records.push(at(4, HERE, &[3, 99], "comment", 2, comment("waits")));
    records.push(at(5, THERE, &[4], "comment", 2, comment("one content")));
    records.push(at(5, THERE, &[4], "comment", 2, comment("another")));
    let projection = project(journal(&records)).expect("a projection");
    let causes = projection.causes_for(HERE);
    assert_eq!(causes.predecessor, Some(event_id(4)), "{causes:?}");
    assert!(causes.predecessor_waits, "{causes:?}");
    assert!(!causes.ids.contains(&event_id(4)), "{causes:?}");
    assert!(!causes.waits, "{causes:?}");
}

#[test]
fn a_last_event_the_frontier_reaches_adds_no_cause() {
    let mut records = base();
    records.push(at(4, THERE, &[3], "comment", 2, comment("built on it")));
    let projection = project(journal(&records)).expect("a projection");
    for machine in [HERE, THERE] {
        let causes = projection.causes_for(machine);
        assert_eq!(causes.ids, vec![event_id(4)], "{causes:?}");
        assert_eq!(causes.predecessor, None, "{causes:?}");
    }
}
