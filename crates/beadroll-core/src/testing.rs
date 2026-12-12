use crate::id::EventId;
use crate::json::{Fields, Object, Value};

pub(crate) fn id(n: u64) -> EventId {
    EventId::parse(&beadroll_test_support::events::id_at(0x0190_0000_0000, n)).unwrap()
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
