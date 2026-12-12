use super::super::Record;
use crate::id::EventId;
use crate::journal::{Journal, JournalOrder};
use crate::json::{Fields, Object, Value};

pub(super) const HERE: &str = "0000aa01";
pub(super) const THERE: &str = "0000bb02";

pub(super) use beadroll_test_support::events::ordered_id as id;

pub(super) fn event_id(n: u128) -> EventId {
    EventId::parse(&id(n)).unwrap()
}

pub(crate) fn event(
    n: u128,
    replica: &str,
    deps: &[u128],
    op: &str,
    issue: u128,
    data: Object,
) -> Value {
    let mut event = Object::new();
    event.insert("v".into(), Value::from(1));
    event.insert("id".into(), Value::from(id(n)));
    event.insert("replica".into(), Value::from(replica));
    let deps = deps.iter().map(|dep| Value::from(id(*dep))).collect();
    event.insert("deps".into(), Value::Array(deps));
    event.insert("op".into(), Value::from(op));
    event.insert("issue".into(), Value::from(id(issue)));
    event.insert("data".into(), Value::from(data));
    Value::from(event)
}

pub(super) fn fields(title: &str) -> Object {
    Fields::new()
        .with("fields", crate::testing::title(title))
        .into_object()
}

pub(super) fn record(value: Value, folder: &str, order: JournalOrder) -> Record {
    Record {
        value,
        replica: folder.to_owned(),
        origin: format!("events/{folder}/000001.jsonl"),
        order,
    }
}

pub(super) fn at(
    n: u128,
    replica: &str,
    deps: &[u128],
    op: &str,
    issue: u128,
    data: Object,
) -> Record {
    record(
        event(n, replica, deps, op, issue, data),
        replica,
        JournalOrder::Sequenced,
    )
}

pub(super) fn base() -> Vec<Record> {
    let mut create = fields("first");
    create.insert("key".into(), Value::from("pr-a1"));
    vec![
        at(1, HERE, &[], "init", 1, Object::new()),
        at(2, HERE, &[1], "create", 2, create),
        at(3, HERE, &[2], "set", 2, fields("second")),
    ]
}

pub(super) fn journal(records: &[Record]) -> Journal {
    super::super::journal_of(records.iter().cloned())
}
