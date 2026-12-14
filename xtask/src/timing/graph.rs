use beadroll_core::journal::{Journal, JournalOrder};
use beadroll_core::json::{Object, Value};
use beadroll_core::replay::replay;
use beadroll_core::state::State;
use beadroll_test_support::json;
use beadroll_test_support::readiness::key;

use super::history::id;
use super::world::profile;
use crate::workspace::{Failure, json_string};

pub(super) const RUNS: usize = 3;

pub(super) const MACHINE: &str = "a";

pub(super) fn event(n: u64, op: &str, data: Object) -> Value {
    event_on(n, op, &id(n), data)
}

pub(super) fn event_on(n: u64, op: &str, issue: &str, data: Object) -> Value {
    let after = n.checked_sub(1).filter(|earlier| *earlier > 0);
    let deps = after.map(id).into_iter().collect();
    super::history::event(id(n), MACHINE, deps, op, issue, Value::from(data))
}

pub(super) fn imported<'a>(n: usize, links: impl Iterator<Item = (&'a str, &'a str)>) -> Object {
    let mut fields = Object::new();
    fields.insert("title".into(), Value::from(format!("issue {n}")));
    let mut data = Object::new();
    data.insert("key".into(), Value::from(key(n)));
    data.insert("fields".into(), Value::from(fields));
    data.insert("imported".into(), Value::from(true));
    let deps: Vec<_> = links
        .map(|(key, kind)| json!({"depends_on_id": key, "type": kind}))
        .collect();
    if !deps.is_empty() {
        data.insert("dangling".into(), Value::Array(deps));
    }
    data
}

pub(super) fn issue_events(
    issues: usize,
    create: impl Fn(usize) -> Object,
) -> impl Iterator<Item = Value> {
    let mut data = Object::new();
    data.insert("prefix".into(), Value::from("ex"));
    let creates = (1..=issues).map(move |n| event(n as u64 + 1, "create", create(n)));
    std::iter::once(event(1, "init", data)).chain(creates)
}

pub(super) fn journal_of(values: impl IntoIterator<Item = Value>) -> Journal {
    let mut journal = Journal::new();
    for value in values {
        journal.add(value, MACHINE, "", JournalOrder::Sequenced);
    }
    journal
}

pub(super) fn linked_state(
    issues: usize,
    links: impl Fn(usize) -> Vec<(String, &'static str)>,
) -> Result<State, Failure> {
    let events = issue_events(issues, |n| {
        imported(n, links(n).iter().map(|(key, kind)| (key.as_str(), *kind)))
    });
    replayed(journal_of(events))
}

fn replayed(journal: Journal) -> Result<State, Failure> {
    replay(journal).map_err(|_| Failure::Failed("the probe needs a key".into()))
}

pub(super) fn fastest_replay(journal: &Journal) -> Result<(f64, State), Failure> {
    super::fastest_of(RUNS, || journal.clone(), replayed)
}

pub(super) fn fastest(ask: impl Fn() -> usize) -> (f64, usize) {
    let Ok(timed) = super::fastest_of(RUNS, || (), |()| Ok::<_, std::convert::Infallible>(ask()));
    timed
}

pub(super) type Question<'s> = (&'static str, Box<dyn Fn() -> usize + 's>);

pub(super) fn report(
    label: Option<&str>,
    unit: &str,
    count: usize,
    default: impl FnOnce() -> String,
) -> String {
    let label = label.map_or_else(default, str::to_owned);
    format!(
        "{{\"label\": {}, \"{unit}\": {count}, \"profile\": {}, \"runs\": {RUNS}, ",
        json_string(&label),
        json_string(profile()),
    )
}
