use beadroll_test_support::events::ordered_id;

use crate::id::EventId;
use crate::json::{Fields, Object, Value};

pub(crate) fn id(n: u64) -> EventId {
    EventId::parse(&beadroll_test_support::events::id_at(0x0190_0000_0000, n)).unwrap()
}

pub(crate) fn journal_id(n: u64) -> String {
    format!("0190{:04x}-0000-7000-8000-{n:012x}", n % 0x1_0000)
}

pub(crate) fn journal_event_id(n: u64) -> EventId {
    EventId::parse(&journal_id(n)).unwrap()
}

pub(crate) fn event_header(
    id: &str,
    replica: &str,
    deps: impl IntoIterator<Item = impl Into<Value>>,
) -> Fields {
    let ids = deps.into_iter().map(Into::into).collect();
    Fields::new()
        .with("v", 1)
        .with("id", id)
        .with("replica", replica)
        .with("deps", Value::Array(ids))
}

/// Returns the typed ID for an event from the ordered history fixtures.
pub(crate) fn ordered_event_id(n: impl TryInto<u64>) -> EventId {
    EventId::parse(&ordered_id(n)).unwrap()
}

pub(crate) fn ordered_event<N: Copy + TryInto<u64>>(
    n: N,
    replica: &str,
    deps: &[N],
    op: &str,
    issue: N,
    data: Object,
) -> Value {
    event_header(
        &ordered_id(n),
        replica,
        deps.iter().copied().map(ordered_id),
    )
    .with("op", op)
    .with("issue", ordered_id(issue))
    .with("data", data)
    .into_value()
}

pub(crate) fn comment(id: &str, replica: &str, deps: &[impl ToString], text: &str) -> Value {
    event_header(id, replica, deps.iter().map(ToString::to_string))
        .with("op", "comment")
        .with("issue", id)
        .with("data", Fields::new().with("text", text))
        .into_value()
}

pub(crate) fn labels(names: &[&str]) -> Object {
    let labels = names.iter().map(|name| Value::from(*name)).collect();
    Fields::new()
        .with("labels", Value::Array(labels))
        .into_object()
}

pub(crate) fn dependency(key: &str, kind: Option<&str>) -> Object {
    Fields::new()
        .with("depends_on_id", key)
        .with_some("type", kind)
        .into_object()
}

pub(crate) fn dependencies<'a>(links: impl Iterator<Item = (&'a str, &'a str)>) -> Vec<Value> {
    links
        .map(|(key, kind)| Value::from(dependency(key, Some(kind))))
        .collect()
}

pub(crate) fn title(text: &str) -> Fields {
    Fields::new().with("title", text)
}

pub(crate) fn creation(key: &str) -> Object {
    Fields::new()
        .with("key", key)
        .with("fields", title(key))
        .into_object()
}

pub(crate) fn imported(key: &str, names: &[&str], links: Vec<Value>) -> Object {
    let mut data = creation(key);
    data.insert("imported".into(), Value::from(true));
    if !names.is_empty() {
        data.extend(labels(names));
    }
    if !links.is_empty() {
        data.insert("dangling".into(), Value::Array(links));
    }
    data
}
