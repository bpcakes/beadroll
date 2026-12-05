use beadroll_core::journal::{Journal, JournalOrder};
use beadroll_core::json::{Object, Value};
use beadroll_core::replay::replay;
use beadroll_core::state::{Edge, Issue, State, Target};

use super::ready::{MACHINE, RUNS, create, event, fastest, key};
use super::world::profile;
use crate::workspace::{Failure, json_string};

fn linked(n: usize) -> Vec<(String, &'static str)> {
    let mut linked = Vec::new();
    if n > 1 {
        linked.push((key(n / 2), "blocks"));
    }
    if n > 1 && n.is_multiple_of(3) {
        linked.push((key(n - 1), "related"));
    }
    linked
}

fn state(issues: usize) -> Result<State, Failure> {
    let mut data = Object::new();
    data.insert("prefix".into(), Value::from("ex"));
    let mut journal = Journal::new();
    journal.add(event(1, "init", data), MACHINE, "", JournalOrder::Sequenced);
    for n in 1..=issues {
        let create = create(n, &linked(n));
        journal.add(
            event(n as u64 + 1, "create", create),
            MACHINE,
            "",
            JournalOrder::Sequenced,
        );
    }
    replay(journal).map_err(|_| Failure::Failed("the probe needs a key".into()))
}

fn listed(detail: &Object) -> usize {
    (detail.get("dependents").and_then(Value::as_array)).map_or(0, <[Value]>::len)
}

fn scanned(state: &State, issue: &Issue) -> usize {
    let uid = Target::Id(issue.uid());
    let mut found = 0;
    for other in state.issues() {
        let mut edges: Vec<&Edge> = other.deps().keys().collect();
        edges.sort();
        found += edges.into_iter().filter(|edge| *edge.to() == uid).count();
    }
    found
}

type Question<'s> = (&'static str, Box<dyn Fn() -> usize + 's>);

fn questions(state: &State) -> Result<[Question<'_>; 7], Failure> {
    let one = (state.issues().nth(state.issues().count() / 4))
        .ok_or_else(|| Failure::Failed("the probe needs an issue".into()))?;
    let hydrated_one = one.hydrated().map_err(|e| Failure::Failed(e.to_string()))?;
    let together = state
        .issues()
        .map(Issue::hydrated)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| Failure::Failed(e.to_string()))?;
    let each = together.clone();
    Ok([
        (
            "together",
            Box::new(move || {
                let details = state.details_of(state.issues());
                (together.iter())
                    .map(|issue| listed(&details.of(*issue)))
                    .sum()
            }),
        ),
        (
            "each",
            Box::new(move || {
                (each.iter())
                    .map(|issue| listed(&state.detail(*issue)))
                    .sum()
            }),
        ),
        (
            "lookup",
            Box::new(|| {
                let dependents = state.dependents_of(state.issues());
                (state.issues())
                    .map(|issue| dependents.of(issue).map_or(0, <[_]>::len))
                    .sum()
            }),
        ),
        (
            "scan",
            Box::new(|| (state.issues()).map(|issue| scanned(state, issue)).sum()),
        ),
        (
            "single",
            Box::new(move || listed(&state.detail(hydrated_one))),
        ),
        (
            "single_lookup",
            Box::new(move || {
                let dependents = state.dependents_of([one]);
                dependents.of(one).map_or(0, <[_]>::len)
            }),
        ),
        ("single_scan", Box::new(move || scanned(state, one))),
    ])
}

pub(crate) fn measure(issues: usize, label: Option<&str>) -> Result<String, Failure> {
    let state = state(issues)?;
    let mut figures = String::new();
    for (question, ask) in questions(&state)? {
        let (seconds, answer) = fastest(ask);
        figures.push_str(&format!(
            "\"{question}_seconds\": {seconds:.6}, \"{question}_dependents\": {answer}, "
        ));
    }
    let label = label.map_or_else(
        || format!("details of {issues} issues and their dependents, seven ways"),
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

    #[test]
    fn the_graph_is_sparse_names_only_issues_and_has_no_parents() {
        let state = state(12).unwrap();
        assert_eq!(state.issues().count(), 12);
        for issue in state.issues() {
            assert!(issue.dangling().is_empty(), "{}", issue.key());
            assert!(state.parents_of(issue).is_empty(), "{}", issue.key());
        }
        let dependents = |n: usize| -> Vec<String> {
            let shown = state.detail(state.resolve(&key(n)).unwrap().hydrated().unwrap());
            (shown["dependents"].as_array().unwrap().iter())
                .map(|dep| {
                    let part = |name: &str| dep[name].as_str().unwrap().to_owned();
                    format!("{} {}", part("id"), part("dependency_type"))
                })
                .collect()
        };
        assert_eq!(dependents(1), ["ex-2 blocks", "ex-3 blocks"]);
        assert_eq!(
            dependents(5),
            ["ex-6 related", "ex-10 blocks", "ex-11 blocks"]
        );
        assert!(dependents(12).is_empty());
    }

    #[test]
    fn the_seven_ways_find_the_same_dependents() {
        let state = state(30).unwrap();
        let answers: Vec<usize> = (questions(&state).unwrap().iter())
            .map(|(_, ask)| ask())
            .collect();
        let edges: usize = (1..=30).map(|n| linked(n).len()).sum();
        assert_eq!(answers, [edges, edges, edges, edges, 3, 3, 3]);
    }
}
