//! The branch tips an issue's events recorded, and whether they show its branch moved.

use beadroll_core::id::EventId;
use beadroll_core::state::{State, Tip};
use beadroll_test_support::events::{Event, id, state};
use beadroll_test_support::{Json, json};

/// A place as an event records it.
fn at(branch: &str, commit: &str) -> Json {
    json!({"branch": branch, "commit": commit})
}

/// A tracker with one issue, event 1, created at `created`, then touched by `later`: each an
/// operation, its payload and the place it was made at, numbered from 2.
fn tracker(created: Option<Json>, later: &[(&str, Json, Option<Json>)]) -> State {
    let placed = |event: Event, place: &Option<Json>| match place {
        Some(place) => event.with("where", place.clone()).json(),
        None => event.json(),
    };
    let init = Event::new(&id(0), "init").data(json!({"prefix": "ex"}));
    let create = Event::new(&id(1), "create")
        .deps(&[&id(0)])
        .data(json!({"key": "ex-one", "fields": {"title": "one"}}));
    let mut events = vec![init.json(), placed(create, &created)];
    for (n, (op, data, place)) in (2u64..).zip(later) {
        let event = Event::new(&id(n), op)
            .deps(&[&id(n - 1)])
            .issue(&id(1))
            .data(data.clone());
        events.push(placed(event, place));
    }
    state(&events)
}

/// Whether the one issue's branch moved, and its last tip since it was created.
fn judged(st: &State) -> (bool, Option<Tip<'_>>) {
    let issue = st.issue(EventId::parse(&id(1)).unwrap()).unwrap();
    (
        issue.hydrated().unwrap().branch_moved(),
        issue.tip_since_created(),
    )
}

fn claim(generation: i64) -> Json {
    json!({"mode": "online", "generation": generation})
}

fn comment() -> Json {
    json!({"text": "progress"})
}

/// A branch created for an issue and not committed to is recorded at one commit however many
/// events are made on it: nothing shows that it moved.
#[test]
fn a_branch_seen_at_one_commit_did_not_move() {
    let st = tracker(
        Some(at("main", "c0")),
        &[
            ("claim", claim(1), Some(at("feat", "c0"))),
            ("comment", comment(), Some(at("feat", "c0"))),
            (
                "set",
                json!({"fields": {"title": "two"}}),
                Some(at("feat", "c0")),
            ),
        ],
    );
    let last = Tip {
        branch: "feat",
        commit: "c0",
    };
    assert_eq!(judged(&st), (false, Some(last)));
}

/// A claim or a comment made on the branch at another commit than the last event's shows it
/// moved; so does the issue's own create.
#[test]
fn a_branch_seen_at_two_commits_moved() {
    let claimed = tracker(
        Some(at("main", "c0")),
        &[
            ("claim", claim(1), Some(at("feat", "c0"))),
            ("comment", comment(), Some(at("feat", "c1"))),
        ],
    );
    let last = Tip {
        branch: "feat",
        commit: "c1",
    };
    assert_eq!(judged(&claimed), (true, Some(last)));
    let commented = tracker(
        None,
        &[
            ("comment", comment(), Some(at("feat", "c0"))),
            (
                "set",
                json!({"fields": {"title": "two"}}),
                Some(at("feat", "c1")),
            ),
        ],
    );
    assert_eq!(judged(&commented), (true, Some(last)));
    let created = tracker(
        Some(at("feat", "c0")),
        &[("comment", comment(), Some(at("feat", "c1")))],
    );
    assert_eq!(judged(&created), (true, Some(last)));
}

/// A claim that ended is still where it was made: a release does not forget the branch's commit.
#[test]
fn an_ended_claim_still_shows_where_the_branch_was() {
    let st = tracker(
        Some(at("main", "c0")),
        &[
            ("claim", claim(1), Some(at("feat", "c0"))),
            ("release", json!({"claim": (id(2))}), Some(at("feat", "c1"))),
        ],
    );
    assert!(judged(&st).0);
    assert!(st.issues().all(|issue| issue.claim().is_none()));
}

/// Events made elsewhere say nothing of the last branch: another branch at another commit, or the
/// same commit under another name, is not that branch moving.
#[test]
fn another_branch_at_another_commit_is_not_the_branch_moving() {
    let st = tracker(
        Some(at("main", "c0")),
        &[
            ("claim", claim(1), Some(at("main", "c1"))),
            ("comment", comment(), Some(at("feat", "c2"))),
        ],
    );
    assert!(!judged(&st).0);
}

/// An issue nothing touched since it was made, or touched only where it was made, has no tip
/// since its create; nor has one whose last event names no branch (a detached HEAD) or no place.
#[test]
fn an_issue_touched_only_where_it_was_created_has_no_later_tip() {
    let untouched = tracker(Some(at("feat", "c0")), &[]);
    assert_eq!(judged(&untouched), (false, None));
    let there = tracker(
        Some(at("feat", "c0")),
        &[("comment", comment(), Some(at("feat", "c0")))],
    );
    assert_eq!(judged(&there), (false, None));
    let detached = tracker(
        Some(at("feat", "c0")),
        &[(
            "comment",
            comment(),
            Some(json!({"branch": null, "commit": "c1"})),
        )],
    );
    assert_eq!(judged(&detached), (false, None));
    let nowhere = tracker(None, &[("comment", comment(), None)]);
    assert_eq!(judged(&nowhere), (false, None));
}
