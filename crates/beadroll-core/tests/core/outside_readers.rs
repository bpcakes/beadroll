//! A program outside this workspace reads a published tracker with the public functions used here.
//! One that nothing in the workspace calls is still in use.

use beadroll_core::configuration::Configuration;
use beadroll_core::journal::Journal;
use beadroll_core::json::{Object, Value, write_lines};
use beadroll_core::op::{DepRemoval, Op, OpName};
use beadroll_core::recap::Window;
use beadroll_core::snapshot::Snapshot;
use beadroll_core::state::Target;
use beadroll_test_support::events::{id, uid as eid};
use beadroll_test_support::json;

use crate::fixtures::{chained, init, tree};

fn events() -> Vec<Value> {
    vec![
        init(0).json(),
        chained(1, "create")
            .data(json!({"key": "ex-one", "fields": {"title": "one"}}))
            .json(),
        chained(2, "create")
            .data(json!({"key": "ex-two", "fields": {"title": "two"}}))
            .json(),
        chained(3, "dep_add")
            .issue(&id(1))
            .data(json!({"to": (id(2)), "type": "blocks"}))
            .json(),
        chained(4, "dep_remove")
            .issue(&id(1))
            .data(json!({"to": (id(2)), "type": "blocks"}))
            .json(),
        chained(5, "rename")
            .issue(&id(1))
            .data(json!({"title": "from a newer bead"}))
            .json(),
    ]
}

#[test]
fn a_reader_can_name_the_operation_of_every_event_it_lists() {
    let snapshot = tree(&events()).snapshot().unwrap();
    let listed: Vec<_> = snapshot
        .recap(Window::All)
        .placed()
        .map(|held| {
            let event = held.event();
            (event.op_name().to_owned(), event.op().kind())
        })
        .collect();
    assert_eq!(
        listed,
        [
            ("init".to_owned(), Some(OpName::Init)),
            ("create".to_owned(), Some(OpName::Create)),
            ("create".to_owned(), Some(OpName::Create)),
            ("dep_add".to_owned(), Some(OpName::DepAdd)),
            ("dep_remove".to_owned(), Some(OpName::DepRemove)),
            ("rename".to_owned(), None),
        ]
    );
}

#[test]
fn a_reader_can_store_operations_by_every_name_there_is() {
    for op in OpName::ALL {
        assert_eq!(OpName::from_name(op.as_str()), Some(op));
        let read = Op::read(op.as_str(), Object::new());
        assert_eq!((read.kind(), read.name()), (Some(op), op.as_str()));
    }
    for stand_in in ["quarantined", "invalid", "rename", ""] {
        assert_eq!(OpName::from_name(stand_in), None, "{stand_in:?}");
        assert_eq!(
            Op::read(stand_in, Object::new()).kind(),
            None,
            "{stand_in:?}"
        );
    }
    assert_eq!((Op::Quarantined.kind(), Op::Invalid.kind()), (None, None));
}

#[test]
fn a_reader_can_follow_what_a_dependency_change_names() {
    let snapshot = tree(&events()).snapshot().unwrap();
    let state = snapshot.state();
    let op = |n| snapshot.event(eid(n)).unwrap().event().op();
    let Op::DepAdd { to, .. } = op(3) else {
        panic!("{:?}", op(3))
    };
    let Op::DepRemove {
        target: DepRemoval::To(removed),
        ..
    } = op(4)
    else {
        panic!("{:?}", op(4))
    };
    assert_eq!((to, to.to_string()), (removed, id(2)));
    assert_eq!(state.target(to).unwrap().key(), "ex-two");
    assert!(state.target(&Target::of("no such issue")).is_none());
}

#[test]
fn a_reader_can_tell_when_a_journal_it_added_to_needs_settling() {
    let mut journal: Journal = tree(&events()).journal();
    assert!(journal.is_settled());
    let conflicting = init(0)
        .replica("aaaa0001")
        .data(json!({"prefix": "other"}))
        .json();
    journal.add_segment(
        write_lines([conflicting]).unwrap().as_bytes(),
        "aaaa0001",
        "events/aaaa0001/000002.jsonl",
    );
    assert!(!journal.is_settled());
    let snapshot = Snapshot::from_journal(journal).unwrap();
    assert!(snapshot.event(eid(0)).unwrap().quarantined());
}

#[test]
fn a_reader_can_learn_which_tracker_a_repository_names() {
    let named =
        Configuration::read(br#"{"workspace":"ws","ref":"refs/beads/other","later":[1]}"#).unwrap();
    assert_eq!(
        (named.workspace(), named.ref_name(), named.remote()),
        (Some("ws"), Some("refs/beads/other"), None)
    );
}
