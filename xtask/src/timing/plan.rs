use std::fmt::Write as _;

use beadroll_core::import::dry_run::problems;
use beadroll_core::import::{plan_import, read_records};
use beadroll_core::journal::{Journal, JournalOrder};
use beadroll_core::json::{Format, Object, Value, write};
use beadroll_core::replay::replay;
use beadroll_core::state::State;

use super::history::id;
use super::world::profile;
use crate::workspace::{Failure, json_string};

const RUNS: usize = 5;

pub(super) const PATH: &str = "issues.jsonl";

fn event(n: u64, op: &str, issue: &str, data: Value) -> Value {
    super::history::event(id(n), "a", (1..n).map(id).collect(), op, issue, data)
}

fn dependency(key: &str) -> Value {
    let mut dep = Object::new();
    dep.insert("depends_on_id".into(), Value::from(key));
    dep.insert("type".into(), Value::from("blocks"));
    Value::from(dep)
}

const KNOWN: &str = "ex-known";

pub(super) fn tracker(waiting: usize) -> Result<State, Failure> {
    let mut data = Object::new();
    data.insert("prefix".into(), Value::from("ex"));
    let mut create = Object::new();
    create.insert("key".into(), Value::from(KNOWN));
    let mut fields = Object::new();
    fields.insert("title".into(), Value::from("known"));
    create.insert("fields".into(), Value::from(fields));
    create.insert("imported".into(), Value::Bool(true));
    let dangling: Vec<Value> = (0..waiting)
        .map(|n| dependency(&format!("ex-d{n}")))
        .collect();
    if !dangling.is_empty() {
        create.insert("dangling".into(), Value::Array(dangling));
    }
    let mut journal = Journal::new();
    for event in [
        event(1, "init", &id(1), Value::from(data)),
        event(2, "create", &id(2), Value::from(create)),
    ] {
        journal.add(event, "a", PATH, JournalOrder::Sequenced);
    }
    replay(journal).map_err(|_| Failure::Failed("the probe's own tracker does not replay".into()))
}

pub(super) fn export(records: usize) -> String {
    let mut out = String::new();
    for n in 0..records {
        let mut record = Object::new();
        record.insert("id".into(), Value::from(format!("ex-{n}")));
        record.insert("title".into(), Value::from(format!("issue {n}")));
        let last = records.saturating_sub(1);
        let to = if n == last { 0 } else { last };
        if records > 1 {
            record.insert(
                "dependencies".into(),
                Value::Array(vec![dependency(&format!("ex-{to}"))]),
            );
        }
        let line = write(&Value::from(record), Format::COMPACT).unwrap_or_default();
        let _ = writeln!(out, "{line}");
    }
    out
}

pub(super) fn reimport(waiting: usize) -> String {
    let mut record = Object::new();
    record.insert("id".into(), Value::from(KNOWN));
    record.insert("title".into(), Value::from("known"));
    let listed: Vec<Value> = (0..waiting)
        .map(|n| dependency(&format!("ex-d{n}")))
        .collect();
    record.insert("dependencies".into(), Value::Array(listed));
    let line = write(&Value::from(record), Format::COMPACT).unwrap_or_default();
    format!("{line}\n")
}

fn fastest<T>(mut call: impl FnMut() -> Result<T, Failure>) -> Result<(f64, T), Failure> {
    super::fastest_of(RUNS, || (), |()| call())
}

pub(crate) fn measure(records: usize, label: Option<&str>) -> Result<String, Failure> {
    let state = tracker(0)?;
    let text = export(records);
    let bytes = text.len();
    let parsed = read_records(&text, PATH)
        .map_err(|error| Failure::Failed(format!("the probe's own export is refused: {error}")))?;
    let (planning, plan) = fastest(|| {
        plan_import(&state, &parsed)
            .map_err(|error| Failure::Failed(format!("planning failed: {error}")))
    })?;
    let (validation, found) = fastest(|| Ok(problems(&state, &text, PATH).len()))?;
    drop(text);
    drop(parsed);
    let waiting = tracker(records)?;
    let again = read_records(&reimport(records), PATH)
        .map_err(|error| Failure::Failed(format!("the probe's own re-import: {error}")))?;
    let (reimporting, retractions) = fastest(|| {
        let plan = plan_import(&waiting, &again)
            .map_err(|error| Failure::Failed(format!("re-planning failed: {error}")))?;
        Ok(plan.steps.len())
    })?;
    let label = label.map_or_else(
        || format!("import plan of {records} records"),
        str::to_owned,
    );
    Ok(format!(
        "{{\"label\": {}, \"records\": {records}, \"export_bytes\": {bytes}, \"profile\": {}, \
         \"runs\": {RUNS}, \"steps\": {}, \"imported\": {}, \"plan_seconds\": {planning:.4}, \
         \"problems\": {found}, \"validate_seconds\": {validation:.4}, \
         \"retractions\": {retractions}, \"reimport_seconds\": {reimporting:.4}, ",
        json_string(&label),
        json_string(profile()),
        plan.steps.len(),
        plan.imported,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_record_depends_on_a_key_at_the_end_of_the_batch() {
        let text = export(4);
        let records = read_records(&text, PATH).unwrap();
        assert_eq!(records.len(), 4);
        let targets: Vec<&str> = records
            .iter()
            .map(|record| {
                record
                    .get("dependencies")
                    .and_then(Value::as_array)
                    .unwrap()[0]
                    .get("depends_on_id")
                    .and_then(Value::as_str)
                    .unwrap()
            })
            .collect();
        assert_eq!(targets, ["ex-3", "ex-3", "ex-3", "ex-0"]);
        assert_eq!(
            export(1).lines().count(),
            1,
            "one record depends on nothing"
        );
    }

    #[test]
    fn the_plan_creates_every_record_and_resolves_every_dependency() {
        let state = tracker(0).unwrap();
        let text = export(8);
        let plan = plan_import(&state, &read_records(&text, PATH).unwrap()).unwrap();
        assert_eq!(plan.imported, 8);
        assert_eq!(plan.steps.len(), 16, "eight creates and eight additions");
        assert!(problems(&state, &text, PATH).is_empty());
    }

    #[test]
    fn a_reimport_looks_every_unresolved_dependency_up_and_takes_none_back() {
        let waiting = tracker(6).unwrap();
        let state = waiting.issues().next().unwrap();
        assert_eq!(state.dangling().len(), 6);
        let text = reimport(6);
        let plan = plan_import(&waiting, &read_records(&text, PATH).unwrap()).unwrap();
        assert_eq!(plan.imported, 0);
        assert!(plan.steps.is_empty(), "every key is still listed: {plan:?}");
        let fewer = reimport(5);
        let plan = plan_import(&waiting, &read_records(&fewer, PATH).unwrap()).unwrap();
        assert_eq!(plan.steps.len(), 1, "{plan:?}");
    }
}
