use beadroll_core::journal::{Journal, JournalOrder};
use beadroll_core::json::{Object, Value};
use beadroll_core::projection::{Extended, Projection, Record, project};

use super::history::stamped;
use super::world::profile;
use crate::workspace::{Failure, json_string};

const RUNS: usize = 3;

const MACHINE: &str = "a";

pub(super) fn id(n: u64) -> String {
    stamped(1_791_558_245_123, n)
}

fn earlier(n: u64) -> String {
    stamped(1_759_935_845_123, n)
}

fn event(n: u64, op: &str, issue: &str, after: Option<u64>, data: Object) -> Value {
    let deps = after.map(id).into_iter().collect();
    super::history::event(id(n), MACHINE, deps, op, issue, Value::from(data))
}

fn event_earlier(n: u64, op: &str, issue: &str, after: Option<&str>, data: Object) -> Value {
    let deps = after.map(str::to_owned).into_iter().collect();
    super::history::event(earlier(n), MACHINE, deps, op, issue, Value::from(data))
}

fn record(value: Value) -> Record {
    Record {
        value,
        replica: MACHINE.to_owned(),
        origin: String::new(),
        order: JournalOrder::Sequenced,
    }
}

pub(super) fn created(n: usize) -> u64 {
    n as u64 + 1
}

fn create(n: usize) -> Object {
    let mut fields = Object::new();
    fields.insert("title".into(), Value::from(format!("issue {n}")));
    fields.insert("status".into(), Value::from("open"));
    let mut data = Object::new();
    data.insert("key".into(), Value::from(format!("ex-{n}")));
    data.insert("fields".into(), Value::from(fields));
    data.insert(
        "labels".into(),
        Value::Array(vec![Value::from("ui"), Value::from("db")]),
    );
    let first = n - (n - 1) % 10;
    if n != first {
        let mut dep = Object::new();
        dep.insert("depends_on_id".into(), Value::from(format!("ex-{first}")));
        dep.insert("type".into(), Value::from("parent-child"));
        data.insert("dangling".into(), Value::Array(vec![Value::from(dep)]));
        data.insert("imported".into(), Value::from(true));
    }
    data
}

fn journal(issues: usize) -> Journal {
    let mut data = Object::new();
    data.insert("prefix".into(), Value::from("ex"));
    let mut journal = Journal::new();
    journal.add(
        event(1, "init", &id(1), None, data),
        MACHINE,
        "",
        JournalOrder::Sequenced,
    );
    for n in 1..=issues {
        let number = created(n);
        let value = event(number, "create", &id(number), Some(number - 1), create(n));
        journal.add(value, MACHINE, "", JournalOrder::Sequenced);
    }
    journal
}

pub(super) fn tracker(issues: usize) -> Result<Projection, Failure> {
    replayed(journal(issues))
}

fn tracker_past_newer(issues: usize) -> Result<Projection, Failure> {
    let mut journal = journal(issues);
    let number = created(issues) + 1;
    let value = event(
        number,
        "archive",
        &id(number),
        Some(number - 1),
        Object::new(),
    );
    journal.add(value, MACHINE, "", JournalOrder::Sequenced);
    replayed(journal)
}

fn replayed(journal: Journal) -> Result<Projection, Failure> {
    project(journal).map_err(|_| Failure::Failed("the probe's own tracker does not replay".into()))
}

fn events(issues: usize, op: &str, payload: impl Fn(usize) -> Object) -> Vec<Record> {
    events_after(created(issues), issues, op, payload)
}

fn events_after(
    last: u64,
    issues: usize,
    op: &str,
    payload: impl Fn(usize) -> Object,
) -> Vec<Record> {
    (1..=issues)
        .map(|n| {
            let number = last + n as u64;
            let issue = id(created(n));
            record(event(number, op, &issue, Some(number - 1), payload(n)))
        })
        .collect()
}

pub(super) fn closes_before_held(issues: usize, head: &str) -> Vec<Record> {
    (1..=issues)
        .map(|n| {
            let number = created(issues) + n as u64;
            let issue = id(created(n));
            let after = if n == 1 {
                head.to_owned()
            } else {
                earlier(number - 1)
            };
            record(event_earlier(
                number,
                "close",
                &issue,
                Some(&after),
                closing(n),
            ))
        })
        .collect()
}

fn churn(issues: usize) -> Vec<Record> {
    let issue = id(created(1));
    (1..=issues)
        .map(|n| {
            let number = created(issues) + n as u64;
            record(event(number, "label_add", &issue, Some(number - 1), {
                let mut data = Object::new();
                data.insert(
                    "labels".into(),
                    Value::Array(vec![Value::from(format!("c{n}"))]),
                );
                data
            }))
        })
        .collect()
}

fn closing(_: usize) -> Object {
    let mut data = Object::new();
    data.insert("reason".into(), Value::from("done"));
    data
}

fn labelling(n: usize) -> Object {
    let mut data = Object::new();
    data.insert(
        "labels".into(),
        Value::Array(vec![Value::from(format!("l{n}"))]),
    );
    data
}

fn wiring(issues: usize) -> impl Fn(usize) -> Object {
    move |n| {
        let mut data = Object::new();
        let next = n % issues.max(1) + 1;
        data.insert("to".into(), Value::from(id(created(next))));
        data.insert("type".into(), Value::from("blocks"));
        data.insert("meta".into(), Value::from(Object::new()));
        data
    }
}

pub(super) fn one_at_a_time(seed: Projection, records: Vec<Record>) -> Result<Projection, Failure> {
    let mut projection = seed;
    for record in records {
        projection = applied(projection, vec![record])?;
    }
    Ok(projection)
}

fn applied(projection: Projection, records: Vec<Record>) -> Result<Projection, Failure> {
    match projection.prepare_extension(records).apply() {
        Ok(Extended::Applied(extended)) => Ok(*extended),
        Ok(Extended::Replay) => Err(Failure::Failed(
            "the probe's own events are declined, so nothing was measured".into(),
        )),
        Err(_) => Err(Failure::Failed("the probe's own events need a key".into())),
    }
}

fn fastest(
    seed: &Projection,
    records: &[Record],
    apply: impl Fn(Projection, Vec<Record>) -> Result<Projection, Failure>,
) -> Result<f64, Failure> {
    let given = || (seed.clone(), records.to_vec());
    super::fastest_of(RUNS, given, |(seed, records)| apply(seed, records)).map(|(best, _)| best)
}

pub(crate) fn measure(issues: usize, label: Option<&str>) -> Result<String, Failure> {
    let seed = tracker(issues)?;
    let closes = events(issues, "close", closing);
    let one_by_one = fastest(&seed, &closes, one_at_a_time)?;
    let in_one_batch = fastest(&seed, &closes, applied)?;
    let closed = one_at_a_time(seed.clone(), closes)?;
    let closed = (closed.state().issues())
        .filter(|issue| issue.status() == "closed")
        .count();
    let labels = fastest(
        &seed,
        &events(issues, "label_add", labelling),
        one_at_a_time,
    )?;
    let churned = fastest(&seed, &churn(issues), applied)?;
    let head = id(created(issues));
    let before_held = fastest(&seed, &closes_before_held(issues, &head), one_at_a_time)?;
    let edges = fastest(
        &seed,
        &events(issues, "dep_add", wiring(issues)),
        one_at_a_time,
    )?;
    let past_newer = fastest(
        &tracker_past_newer(issues)?,
        &events_after(created(issues) + 1, issues, "close", closing),
        one_at_a_time,
    )?;
    let label = label.map_or_else(
        || format!("projection extended on {issues} issues"),
        str::to_owned,
    );
    Ok(format!(
        "{{\"label\": {}, \"issues\": {issues}, \"profile\": {}, \"runs\": {RUNS}, \
         \"closed\": {closed}, \"close_one_by_one_seconds\": {one_by_one:.4}, \
         \"close_in_one_batch_seconds\": {in_one_batch:.4}, \
         \"close_before_held_one_by_one_seconds\": {before_held:.4}, \
         \"label_one_by_one_seconds\": {labels:.4}, \
         \"label_one_issue_in_one_batch_seconds\": {churned:.4}, \
         \"dep_one_by_one_seconds\": {edges:.4}, \
         \"close_past_newer_one_by_one_seconds\": {past_newer:.4}, ",
        json_string(&label),
        json_string(profile()),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_tracker_holds_every_issue_with_its_labels_and_a_tenth_of_them_a_parent() {
        let seed = tracker(20).unwrap();
        let state = seed.state();
        assert_eq!(state.issues().count(), 20);
        assert!(
            (state.issues()).all(|issue| issue.labels().len() == 2),
            "every issue keeps the labels its create carried"
        );
        let parents: Vec<usize> = (state.issues())
            .filter(|issue| !state.children(issue.uid()).is_empty())
            .map(|issue| state.children(issue.uid()).len())
            .collect();
        assert_eq!(parents, [9, 9], "a tenth of them is a parent of nine");
        assert_eq!(seed.heads().len(), 1, "one machine's journal, one head");
    }

    #[test]
    fn closing_one_at_a_time_and_in_one_batch_make_the_same_state() {
        let seed = tracker(12).unwrap();
        let closes = events(12, "close", closing);
        let singly = one_at_a_time(seed.clone(), closes.clone()).unwrap();
        let batched = applied(seed, closes).unwrap();
        let closed = |projection: &Projection| {
            (projection.state().issues())
                .filter(|issue| issue.status() == "closed")
                .count()
        };
        assert_eq!(closed(&singly), 12);
        assert_eq!(closed(&batched), 12);
        assert_eq!(singly.heads(), batched.heads());
    }

    #[test]
    fn a_churning_batch_changes_one_issue_and_its_ids_come_after_the_trackers() {
        let seed = tracker(6).unwrap();
        let batch = churn(6);
        assert_eq!(batch.len(), 6);
        let issue = id(created(1));
        assert!(
            (batch.iter()).all(|r| r.value.get("issue").and_then(Value::as_str) == Some(&*issue)),
            "every one is about the first issue"
        );
        let churned = applied(seed, batch).unwrap();
        let labels: Vec<&str> = (churned.state().issues())
            .find(|held| held.uid().to_string() == issue)
            .unwrap()
            .labels()
            .iter()
            .map(String::as_str)
            .collect();
        assert_eq!(labels, ["c1", "c2", "c3", "c4", "c5", "c6", "db", "ui"]);
    }

    #[test]
    fn the_closes_written_earlier_sort_before_every_id_the_tracker_holds() {
        let seed = tracker(6).unwrap();
        let head = id(created(6));
        let batch = closes_before_held(6, &head);
        for held in &batch {
            let written = held.value.get("id").and_then(Value::as_str).unwrap();
            assert!(written < head.as_str(), "{written} comes before {head}");
        }
        let closed = one_at_a_time(seed, batch).unwrap();
        assert_eq!(
            (closed.state().issues())
                .filter(|issue| issue.status() == "closed")
                .count(),
            6
        );
    }

    #[test]
    fn closes_after_an_event_replay_sets_aside_are_taken_one_at_a_time() {
        let seed = tracker_past_newer(8).unwrap();
        let reported: Vec<&str> = (seed.state().integrity().iter())
            .map(|entry| entry.problem.as_str())
            .collect();
        assert_eq!(reported, ["unknown operation 'archive'"]);
        let closes = events_after(created(8) + 1, 8, "close", closing);
        let closed = one_at_a_time(seed, closes).unwrap();
        assert_eq!(
            (closed.state().issues())
                .filter(|issue| issue.status() == "closed")
                .count(),
            8
        );
    }

    #[test]
    fn a_label_added_is_one_the_issue_lacked_and_an_edge_added_is_one_it_lacked() {
        let seed = tracker(10).unwrap();
        let labelled = one_at_a_time(seed.clone(), events(10, "label_add", labelling)).unwrap();
        assert!(
            (labelled.state().issues()).all(|issue| issue.labels().len() == 3),
            "each issue gains a label of its own"
        );
        let wired = one_at_a_time(seed, events(10, "dep_add", wiring(10))).unwrap();
        let blocks = (wired.state().issues())
            .filter(|issue| (issue.deps().keys()).any(|edge| edge.kind() == "blocks"))
            .count();
        assert_eq!(blocks, 10, "each issue gains an edge of its own");
    }
}
