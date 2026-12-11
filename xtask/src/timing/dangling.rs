use std::time::Instant;

use beadroll_core::journal::{Journal, JournalOrder};
use beadroll_core::json::{Object, Value};
use beadroll_core::projection::{Extended, Projection, Record, project};
use beadroll_core::replay::replay;
use beadroll_core::state::State;

use super::history::id;
use super::world::profile;
use crate::workspace::{Failure, json_string};

const RUNS: usize = 3;

const MACHINE: &str = "a";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Shape {
    Plain,
    Never,
    Arriving,
    OneAwaitsMany,
    OneHasMany,
}

impl Shape {
    const ALL: [Shape; 5] = [
        Shape::Plain,
        Shape::Never,
        Shape::Arriving,
        Shape::OneAwaitsMany,
        Shape::OneHasMany,
    ];

    fn name(self) -> &'static str {
        match self {
            Shape::Plain => "plain",
            Shape::Never => "never",
            Shape::Arriving => "arriving",
            Shape::OneAwaitsMany => "one_awaits_many",
            Shape::OneHasMany => "one_has_many",
        }
    }

    fn named(self, n: usize, issues: usize) -> Vec<String> {
        let half = issues / 2;
        match self {
            Shape::Plain => Vec::new(),
            Shape::Never => vec![format!("ex-gone-{n}")],
            Shape::Arriving if n <= half => vec![key(half + n)],
            Shape::Arriving => Vec::new(),
            Shape::OneAwaitsMany if n == 1 => (2..=issues).map(key).collect(),
            Shape::OneAwaitsMany => Vec::new(),
            Shape::OneHasMany if n == issues => (1..issues).map(key).collect(),
            Shape::OneHasMany => Vec::new(),
        }
    }
}

fn key(n: usize) -> String {
    format!("ex-{n}")
}

fn event(n: u64, op: &str, data: Object) -> Value {
    event_on(n, op, &id(n), data)
}

fn event_on(n: u64, op: &str, issue: &str, data: Object) -> Value {
    let after = n.checked_sub(1).filter(|earlier| *earlier > 0);
    let deps = after.map(id).into_iter().collect();
    super::history::event(id(n), MACHINE, deps, op, issue, Value::from(data))
}

fn create(n: usize, named: &[String]) -> Object {
    let mut fields = Object::new();
    fields.insert("title".into(), Value::from(format!("issue {n}")));
    let mut data = Object::new();
    data.insert("key".into(), Value::from(key(n)));
    data.insert("fields".into(), Value::from(fields));
    data.insert("imported".into(), Value::from(true));
    if !named.is_empty() {
        let deps = (named.iter())
            .map(|named| {
                let mut dep = Object::new();
                dep.insert("depends_on_id".into(), Value::from(named.as_str()));
                dep.insert("type".into(), Value::from("blocks"));
                Value::from(dep)
            })
            .collect();
        data.insert("dangling".into(), Value::Array(deps));
    }
    data
}

fn events(shape: Shape, issues: usize) -> Vec<Value> {
    let mut data = Object::new();
    data.insert("prefix".into(), Value::from("ex"));
    let creates =
        (1..=issues).map(|n| event(n as u64 + 1, "create", create(n, &shape.named(n, issues))));
    std::iter::once(event(1, "init", data))
        .chain(creates)
        .collect()
}

pub(super) fn journal(shape: Shape, issues: usize) -> Journal {
    let mut journal = Journal::new();
    for value in events(shape, issues) {
        journal.add(value, MACHINE, "", JournalOrder::Sequenced);
    }
    journal
}

pub(super) fn added(issues: usize) -> Journal {
    journal_of(dep_events(issues, &["dep_add"]))
}

#[cfg(test)]
pub(super) fn removed(issues: usize) -> Journal {
    journal_of(dep_events(issues, &["dep_add", "dep_remove"]))
}

#[cfg(test)]
pub(super) fn unbound(issues: usize) -> Journal {
    let mut values = events(Shape::OneHasMany, issues);
    let last = id(issues as u64 + 1);
    for n in 1..issues {
        let mut data = Object::new();
        data.insert("key".into(), Value::from(key(n)));
        data.insert("type".into(), Value::from("blocks"));
        values.push(event_on(values.len() as u64 + 1, "dep_remove", &last, data));
    }
    journal_of(values)
}

fn dep_events(issues: usize, ops: &[&str]) -> Vec<Value> {
    let mut values = events(Shape::Plain, issues);
    let first = id(2);
    for op in ops {
        for n in 2..=issues {
            let mut data = Object::new();
            data.insert("to".into(), Value::from(id(n as u64 + 1)));
            if *op == "dep_add" || n % 2 == 0 {
                data.insert("type".into(), Value::from("blocks"));
            }
            values.push(event_on(values.len() as u64 + 1, op, &first, data));
        }
    }
    values
}

fn journal_of(values: Vec<Value>) -> Journal {
    let mut journal = Journal::new();
    for value in values {
        journal.add(value, MACHINE, "", JournalOrder::Sequenced);
    }
    journal
}

fn extension(shape: Shape, issues: usize) -> Result<(Projection, Vec<Record>), Failure> {
    let mut events = events(shape, issues);
    let rest = events.split_off(events.len().min(2));
    let mut first = Journal::new();
    for value in events {
        first.add(value, MACHINE, "", JournalOrder::Sequenced);
    }
    let seed = project(first).map_err(|_| Failure::Failed("the probe needs a key".into()))?;
    let records = (rest.into_iter())
        .map(|value| Record {
            value,
            replica: MACHINE.to_owned(),
            origin: String::new(),
            order: JournalOrder::Sequenced,
        })
        .collect();
    Ok((seed, records))
}

fn fastest_taken(seed: &Projection, records: &[Record]) -> Result<(f64, (usize, usize)), Failure> {
    let mut best = f64::INFINITY;
    let mut counts = (0, 0);
    for _ in 0..RUNS {
        let (mut projection, records) = (seed.clone(), records.to_vec());
        let clock = Instant::now();
        for record in records {
            projection = match projection.prepare_extension(vec![record]).apply() {
                Ok(Extended::Applied(extended)) => *extended,
                Ok(Extended::Replay) => {
                    return Err(Failure::Failed(
                        "the probe's own creates are declined".into(),
                    ));
                }
                Err(_) => return Err(Failure::Failed("the probe needs a key".into())),
            };
        }
        best = best.min(clock.elapsed().as_secs_f64());
        counts = counted(projection.state());
    }
    Ok((best, counts))
}

fn counted(state: &State) -> (usize, usize) {
    (state.issues()).fold((0, 0), |(edges, waiting), issue| {
        (edges + issue.deps().len(), waiting + issue.dangling().len())
    })
}

fn fastest(journal: &Journal) -> Result<(f64, (usize, usize)), Failure> {
    let (best, state) = super::fastest_of(
        RUNS,
        || journal.clone(),
        |trial| replay(trial).map_err(|_| Failure::Failed("the probe needs a key".into())),
    )?;
    Ok((best, counted(&state)))
}

pub(crate) fn measure(issues: usize, label: Option<&str>) -> Result<String, Failure> {
    let mut figures = String::new();
    for shape in Shape::ALL {
        let (seconds, (edges, waiting)) = fastest(&journal(shape, issues))?;
        let name = shape.name();
        figures.push_str(&format!(
            "\"{name}_seconds\": {seconds:.4}, \"{name}_edges\": {edges}, \
             \"{name}_waiting\": {waiting}, "
        ));
    }
    let (seconds, (edges, waiting)) = fastest(&added(issues))?;
    figures.push_str(&format!(
        "\"one_added_many_seconds\": {seconds:.4}, \"one_added_many_edges\": {edges}, \
         \"one_added_many_waiting\": {waiting}, "
    ));
    for shape in [Shape::Plain, Shape::OneAwaitsMany] {
        let (seed, records) = extension(shape, issues)?;
        let (seconds, (edges, waiting)) = fastest_taken(&seed, &records)?;
        let name = shape.name();
        figures.push_str(&format!(
            "\"{name}_taken_one_a_batch_seconds\": {seconds:.4}, \
             \"{name}_taken_one_a_batch_edges\": {edges}, \
             \"{name}_taken_one_a_batch_waiting\": {waiting}, "
        ));
    }
    let label = label.map_or_else(
        || format!("replay of {issues} creates naming keys not yet issues"),
        str::to_owned,
    );
    Ok(format!(
        "{{\"label\": {}, \"issues\": {issues}, \"profile\": {}, \"runs\": {RUNS}, {figures}",
        json_string(&label),
        json_string(profile()),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct IssueShape {
        key: String,
        to: Vec<String>,
        waiting: usize,
    }

    fn shape_of(shape: Shape, issues: usize) -> Vec<IssueShape> {
        let state = replay(journal(shape, issues)).unwrap();
        (state.issues())
            .map(|issue| {
                let to: Vec<String> = (issue.deps().keys())
                    .map(|edge| state.target_key(edge.to()).into_owned())
                    .collect();
                IssueShape {
                    key: issue.key().to_owned(),
                    to,
                    waiting: issue.dangling().len(),
                }
            })
            .collect()
    }

    #[test]
    fn the_control_names_no_key_that_waits() {
        let state = replay(journal(Shape::Plain, 6)).unwrap();
        assert_eq!(state.issues().count(), 6);
        assert_eq!(counted(&state), (0, 0));
    }

    #[test]
    fn a_key_that_never_arrives_leaves_every_issue_waiting() {
        let state = replay(journal(Shape::Never, 6)).unwrap();
        assert_eq!(
            counted(&state),
            (0, 6),
            "one dependency each, still waiting"
        );
    }

    #[test]
    fn the_first_half_waits_for_the_second_and_each_gets_its_edge() {
        let shape = shape_of(Shape::Arriving, 6);
        let edges: Vec<(&str, Vec<&str>)> = (shape.iter())
            .map(|issue| {
                assert_eq!(
                    issue.waiting, 0,
                    "{} waits for nothing once all are made",
                    issue.key
                );
                (
                    issue.key.as_str(),
                    issue.to.iter().map(String::as_str).collect(),
                )
            })
            .collect();
        assert_eq!(
            edges,
            [
                ("ex-1", vec!["ex-4"]),
                ("ex-2", vec!["ex-5"]),
                ("ex-3", vec!["ex-6"]),
                ("ex-4", vec![]),
                ("ex-5", vec![]),
                ("ex-6", vec![]),
            ]
        );
    }

    #[test]
    fn one_issue_waits_for_every_other_and_ends_with_an_edge_to_each() {
        let shape = shape_of(Shape::OneAwaitsMany, 6);
        let first = &shape[0];
        assert_eq!(first.key, "ex-1");
        assert_eq!(first.to, ["ex-2", "ex-3", "ex-4", "ex-5", "ex-6"]);
        assert_eq!(first.waiting, 0);
        assert!(
            shape[1..]
                .iter()
                .all(|issue| issue.to.is_empty() && issue.waiting == 0)
        );
        let mut data = Object::new();
        data.insert("prefix".into(), Value::from("ex"));
        let mut alone = Journal::new();
        alone.add(event(1, "init", data), MACHINE, "", JournalOrder::Sequenced);
        let waiting = create(1, &Shape::OneAwaitsMany.named(1, 6));
        alone.add(
            event(2, "create", waiting),
            MACHINE,
            "",
            JournalOrder::Sequenced,
        );
        assert_eq!(counted(&replay(alone).unwrap()), (0, 5));
    }

    #[test]
    fn a_projection_takes_the_keys_one_create_a_batch_and_ends_as_replay_does() {
        for shape in [Shape::Plain, Shape::OneAwaitsMany] {
            let (seed, records) = extension(shape, 6).unwrap();
            assert_eq!(seed.state().issues().count(), 1, "the first issue alone");
            assert_eq!(records.len(), 5);
            let (_, counts) = fastest_taken(&seed, &records).unwrap();
            assert_eq!(
                counts,
                counted(&replay(journal(shape, 6)).unwrap()),
                "{shape:?}"
            );
        }
        let (seed, _) = extension(Shape::OneAwaitsMany, 6).unwrap();
        assert_eq!(
            counted(seed.state()),
            (0, 5),
            "it waits for every other's key"
        );
    }

    #[test]
    fn dep_add_gives_the_first_issue_the_same_edges_one_event_each() {
        let state = replay(added(6)).unwrap();
        assert_eq!(counted(&state), (5, 0));
        let first = state.issues().next().unwrap();
        let to: Vec<String> = (first.deps().keys())
            .map(|edge| state.target_key(edge.to()).into_owned())
            .collect();
        assert_eq!(first.key(), "ex-1");
        assert_eq!(to, ["ex-2", "ex-3", "ex-4", "ex-5", "ex-6"]);
    }

    #[test]
    fn dep_remove_by_key_takes_every_edge_the_import_gave_back() {
        let state = replay(unbound(6)).unwrap();
        assert_eq!(counted(&state), (0, 0));
        let last = state.issues().last().unwrap();
        assert_eq!(last.key(), "ex-6");
        assert_eq!(
            last.deps().tag_ids().len(),
            5,
            "each edge keeps its place, emptied"
        );
    }

    #[test]
    fn dep_remove_takes_every_edge_dep_add_gave_back() {
        let state = replay(removed(6)).unwrap();
        assert_eq!(counted(&state), (0, 0));
        let first = state.issues().next().unwrap();
        assert_eq!(
            first.deps().tag_ids().len(),
            5,
            "each edge keeps its place, emptied"
        );
    }

    #[test]
    fn its_control_gets_the_same_edges_from_keys_that_have_their_issues() {
        let shape = shape_of(Shape::OneHasMany, 6);
        let last = &shape[5];
        assert_eq!(last.key, "ex-6");
        assert_eq!(last.to, ["ex-1", "ex-2", "ex-3", "ex-4", "ex-5"]);
        assert_eq!(last.waiting, 0);
        assert!(
            shape[..5]
                .iter()
                .all(|issue| issue.to.is_empty() && issue.waiting == 0)
        );
    }
}
