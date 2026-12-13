use beadroll_core::json::{Object, Value};
use beadroll_core::state::{Edge, Issue, State, Target};

use beadroll_test_support::readiness::sparse_links;

use super::graph::{self, Question, fastest};
use crate::workspace::Failure;

fn state(issues: usize) -> Result<State, Failure> {
    graph::linked_state(issues, sparse_links)
}

fn listed(detail: &Object) -> usize {
    detail
        .get("dependents")
        .and_then(Value::as_array)
        .map_or(0, <[_]>::len)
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
                    .map(|issue| listed(&details.of(*issue).into_object()))
                    .sum()
            }),
        ),
        (
            "each",
            Box::new(move || {
                (each.iter())
                    .map(|issue| listed(&state.detail(*issue).into_object()))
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
            Box::new(move || listed(&state.detail(hydrated_one).into_object())),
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
    let mut report = graph::report(label, "issues", issues, || {
        format!("details of {issues} issues and their dependents, seven ways")
    });
    for (question, ask) in questions(&state)? {
        let (seconds, answer) = fastest(ask);
        report.push_str(&format!(
            "\"{question}_seconds\": {seconds:.6}, \"{question}_dependents\": {answer}, "
        ));
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use beadroll_test_support::readiness::key;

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
            shown
                .dependents
                .iter()
                .map(|dep| format!("{} {}", dep.id, dep.dependency_type))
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
        let edges: usize = (1..=30).map(|n| sparse_links(n).len()).sum();
        assert_eq!(answers, [edges, edges, edges, edges, 3, 3, 3]);
    }
}
