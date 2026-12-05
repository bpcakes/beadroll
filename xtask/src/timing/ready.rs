use beadroll_core::journal::{Journal, JournalOrder};
use beadroll_core::json::{Object, Value};
use beadroll_core::query::ReadyScope;
use beadroll_core::replay::replay;
use beadroll_core::state::State;

use super::history::id;
use super::world::profile;
use crate::workspace::{Failure, json_string};

pub(super) const RUNS: usize = 3;

const WIDTH: usize = 4;

const GATED_ROWS: usize = 16;

const GATES: usize = GATED_ROWS * WIDTH;

pub(super) const MACHINE: &str = "a";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Shape {
    ChainHeld,
    ChainFree,
    LatticeHeld,
    LatticeGated,
}

impl Shape {
    const ALL: [Shape; 4] = [
        Shape::ChainHeld,
        Shape::ChainFree,
        Shape::LatticeHeld,
        Shape::LatticeGated,
    ];

    fn name(self) -> &'static str {
        match self {
            Shape::ChainHeld => "chain_held",
            Shape::ChainFree => "chain_free",
            Shape::LatticeHeld => "lattice_held",
            Shape::LatticeGated => "lattice_gated",
        }
    }

    fn linked(self, n: usize) -> Vec<(String, &'static str)> {
        match self {
            Shape::ChainHeld if n == 2 => vec![(key(1), "blocks")],
            Shape::ChainHeld | Shape::ChainFree if n > 2 => vec![(key(n - 1), "parent-child")],
            Shape::ChainHeld | Shape::ChainFree => Vec::new(),
            Shape::LatticeHeld if n == 1 => Vec::new(),
            Shape::LatticeHeld => {
                let (row, column) = ((n - 2) / WIDTH, (n - 2) % WIDTH);
                if row == 0 {
                    return vec![(key(1), "blocks")];
                }
                let above = |column: usize| key(2 + (row - 1) * WIDTH + column % WIDTH);
                vec![
                    (above(column), "parent-child"),
                    (above(column + 1), "parent-child"),
                ]
            }
            Shape::LatticeGated if n <= GATES => Vec::new(),
            Shape::LatticeGated => {
                let (row, column) = ((n - GATES - 1) / WIDTH, (n - GATES - 1) % WIDTH);
                let mut linked = Vec::new();
                if row < GATED_ROWS {
                    linked.push((key(n - GATES), "blocks"));
                }
                if row > 0 {
                    let above = |column: usize| key(GATES + 1 + (row - 1) * WIDTH + column % WIDTH);
                    linked.push((above(column), "parent-child"));
                    linked.push((above(column + 1), "parent-child"));
                }
                linked
            }
        }
    }
}

pub(super) fn key(n: usize) -> String {
    format!("ex-{n}")
}

pub(super) fn event(n: u64, op: &str, data: Object) -> Value {
    let after = n.checked_sub(1).filter(|earlier| *earlier > 0);
    let deps = after.map(id).into_iter().collect();
    super::history::event(id(n), MACHINE, deps, op, &id(n), Value::from(data))
}

pub(super) fn create(n: usize, linked: &[(String, &str)]) -> Object {
    let mut fields = Object::new();
    fields.insert("title".into(), Value::from(format!("issue {n}")));
    let mut data = Object::new();
    data.insert("key".into(), Value::from(key(n)));
    data.insert("fields".into(), Value::from(fields));
    data.insert("imported".into(), Value::from(true));
    if !linked.is_empty() {
        let deps = (linked.iter())
            .map(|(named, kind)| {
                let mut dep = Object::new();
                dep.insert("depends_on_id".into(), Value::from(named.as_str()));
                dep.insert("type".into(), Value::from(*kind));
                Value::from(dep)
            })
            .collect();
        data.insert("dangling".into(), Value::Array(deps));
    }
    data
}

fn state(shape: Shape, issues: usize) -> Result<State, Failure> {
    let mut data = Object::new();
    data.insert("prefix".into(), Value::from("ex"));
    let mut journal = Journal::new();
    journal.add(event(1, "init", data), MACHINE, "", JournalOrder::Sequenced);
    for n in 1..=issues {
        let create = create(n, &shape.linked(n));
        journal.add(
            event(n as u64 + 1, "create", create),
            MACHINE,
            "",
            JournalOrder::Sequenced,
        );
    }
    replay(journal).map_err(|_| Failure::Failed("the probe needs a key".into()))
}

pub(super) fn fastest(ask: impl Fn() -> usize) -> (f64, usize) {
    let Ok(timed) = super::fastest_of(RUNS, || (), |()| Ok::<_, std::convert::Infallible>(ask()));
    timed
}

type Question<'s> = (&'static str, Box<dyn Fn() -> usize + 's>);

fn questions(state: &State) -> [Question<'_>; 5] {
    [
        (
            "analysis",
            Box::new(|| {
                let readiness = state.readiness();
                state.issues().filter(|i| readiness.is_blocked(i)).count()
            }),
        ),
        ("ready", Box::new(|| state.ready(ReadyScope::All).len())),
        (
            "each",
            Box::new(|| state.issues().filter(|i| state.is_blocked(i)).count()),
        ),
        (
            "lists",
            Box::new(|| {
                (state.issues())
                    .filter(|i| !state.open_blockers(i).is_empty())
                    .count()
            }),
        ),
        (
            "lists_all",
            Box::new(|| {
                let lists = state.blocker_lists();
                (state.issues()).filter(|i| !lists.of(i).is_empty()).count()
            }),
        ),
    ]
}

fn listed(state: &State) -> usize {
    let lists = state.blocker_lists();
    state.issues().map(|issue| lists.of(issue).len()).sum()
}

pub(crate) fn measure(issues: usize, label: Option<&str>) -> Result<String, Failure> {
    let mut figures = String::new();
    for shape in Shape::ALL {
        let state = state(shape, issues)?;
        let name = shape.name();
        figures.push_str(&format!("\"{name}_listed\": {}, ", listed(&state)));
        for (question, ask) in questions(&state) {
            let (seconds, answer) = fastest(ask);
            let counted = if question == "ready" { "ready" } else { "held" };
            figures.push_str(&format!(
                "\"{name}_{question}_seconds\": {seconds:.4}, \"{name}_{question}_{counted}\": {answer}, "
            ));
        }
    }
    let label = label.map_or_else(
        || format!("readiness of {issues} issues judged five ways"),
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

    fn answers(shape: Shape, issues: usize) -> Vec<usize> {
        let state = state(shape, issues).unwrap();
        assert_eq!(state.issues().count(), issues);
        questions(&state).iter().map(|(_, ask)| ask()).collect()
    }

    #[test]
    fn the_held_chain_holds_every_issue_but_the_prerequisite() {
        assert_eq!(answers(Shape::ChainHeld, 10), [9, 1, 9, 9, 9]);
        assert_eq!(listed(&state(Shape::ChainHeld, 10).unwrap()), 9);
    }

    #[test]
    fn the_free_chain_holds_nothing() {
        assert_eq!(answers(Shape::ChainFree, 10), [0, 10, 0, 0, 0]);
    }

    #[test]
    fn the_lattice_holds_every_row_through_two_parents_each() {
        assert_eq!(answers(Shape::LatticeHeld, 13), [12, 1, 12, 12, 12]);
        let state = state(Shape::LatticeHeld, 13).unwrap();
        let parents = |n: usize| -> Vec<String> {
            let issue = state.resolve(&key(n)).unwrap();
            (state.parents_of(issue).iter())
                .map(|parent| parent.key().to_owned())
                .collect()
        };
        assert!(parents(2).is_empty(), "the first row waits for issue 1");
        assert_eq!(
            state.open_blockers(state.resolve(&key(5)).unwrap()).len(),
            1
        );
        assert_eq!(parents(6), [key(2), key(3)]);
        assert_eq!(parents(9), [key(2), key(5)], "the row wraps around");
        assert_eq!(parents(13), [key(6), key(9)]);
    }

    #[test]
    fn the_gated_lattice_lists_every_gate_beneath_its_gated_rows() {
        let issues = GATES + (GATED_ROWS + 4) * WIDTH;
        assert_eq!(
            answers(Shape::LatticeGated, issues),
            [
                issues - GATES,
                GATES,
                issues - GATES,
                issues - GATES,
                issues - GATES
            ]
        );
        let state = state(Shape::LatticeGated, issues).unwrap();
        let lists = state.blocker_lists();
        let last = state.resolve(&key(issues)).unwrap();
        assert_eq!(lists.of(last).len(), GATES, "every gate");
        assert_eq!(state.open_blockers(last).len(), GATES);
        let first = state.resolve(&key(GATES + 1)).unwrap();
        assert_eq!(lists.of(first).len(), 1, "its own gate");
    }

    #[test]
    fn every_shape_names_only_keys_that_have_their_issues() {
        for shape in Shape::ALL {
            let state = state(shape, 12).unwrap();
            assert!(
                state.issues().all(|issue| issue.dangling().is_empty()),
                "{shape:?}"
            );
        }
    }
}
