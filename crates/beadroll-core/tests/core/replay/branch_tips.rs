//! The branch tip an issue was last worked on, and whether someone who held it was there.

use beadroll_core::id::EventId;
use beadroll_core::state::{State, Tip};
use beadroll_test_support::events::{Event, id, state};
use beadroll_test_support::{Json, json};

/// A place as an event records it.
fn at(branch: &str, commit: &str) -> Json {
    json!({"branch": branch, "commit": commit})
}

/// A tracker with one issue, event 1, created at `created` by thread `a`, then touched by `later`:
/// each the thread that wrote it, an operation, its payload and the place it was made at, numbered
/// from 2.
fn tracker(created: Option<Json>, later: &[(&str, &str, Json, Option<Json>)]) -> State {
    let placed = |event: Event, place: &Option<Json>| match place {
        Some(place) => event.with("where", place.clone()).json(),
        None => event.json(),
    };
    let init = Event::new(&id(0), "init").data(json!({"prefix": "ex"}));
    let create = Event::new(&id(1), "create")
        .deps(&[&id(0)])
        .data(json!({"key": "ex-one", "fields": {"title": "one"}}));
    let mut events = vec![init.json(), placed(create, &created)];
    for (n, (thread, op, data, place)) in (2u64..).zip(later) {
        let event = Event::new(&id(n), op)
            .actor(json!({"agent": "test", "thread": (*thread)}))
            .deps(&[&id(n - 1)])
            .issue(&id(1))
            .data(data.clone());
        events.push(placed(event, place));
    }
    state(&events)
}

/// Whether someone who held the one issue was at its last tip, and its last tip since it was
/// created.
fn judged(st: &State) -> (bool, Option<Tip<'_>>) {
    let issue = st.issue(EventId::parse(&id(1)).unwrap()).unwrap();
    (
        issue.hydrated().unwrap().held_at_last_tip(),
        issue.tip_since_created(),
    )
}

fn claim(generation: i64) -> Json {
    json!({"mode": "online", "generation": generation})
}

fn comment() -> Json {
    json!({"text": "progress"})
}

fn retitle() -> Json {
    json!({"fields": {"title": "two"}})
}

/// A claim made at the last tip shows its holder was there, whatever was done there since, and
/// also once it has ended.
#[test]
fn a_claim_made_at_the_last_tip_shows_a_holder_there() {
    let last = Tip {
        branch: "feat",
        commit: "c1",
    };
    let held = tracker(
        Some(at("main", "c0")),
        &[
            ("a", "claim", claim(1), Some(at("feat", "c1"))),
            ("b", "set", retitle(), Some(at("feat", "c1"))),
        ],
    );
    assert_eq!(judged(&held), (true, Some(last)));
    let released = tracker(
        Some(at("main", "c0")),
        &[
            ("a", "claim", claim(1), Some(at("feat", "c1"))),
            (
                "a",
                "release",
                json!({"claim": (id(2))}),
                Some(at("feat", "c1")),
            ),
        ],
    );
    assert_eq!(judged(&released), (true, Some(last)));
    assert!(released.issues().all(|issue| issue.claim().is_none()));
}

/// A comment at the last tip by someone who held the issue shows a holder there, although the
/// claim was made on another branch and has ended: work on one branch, then a note and a release
/// from the branch the work was moved to.
#[test]
fn a_holders_comment_at_the_last_tip_shows_a_holder_there() {
    let st = tracker(
        Some(at("work", "c0")),
        &[
            ("a", "claim", claim(1), Some(at("work", "c0"))),
            ("a", "comment", comment(), Some(at("feat", "c1"))),
            (
                "a",
                "release",
                json!({"claim": (id(2))}),
                Some(at("feat", "c1")),
            ),
        ],
    );
    let last = Tip {
        branch: "feat",
        commit: "c1",
    };
    assert_eq!(judged(&st), (true, Some(last)));
}

/// What anyone else did at the last tip says nothing of the issue's own work: a comment by
/// someone who never held it, on an issue nobody held or one held elsewhere, and a field set
/// there by its holder, of which the issue keeps no author.
#[test]
fn an_event_by_someone_who_never_held_it_shows_no_holder_there() {
    let unheld = tracker(
        Some(at("main", "c0")),
        &[("b", "comment", comment(), Some(at("feat", "c1")))],
    );
    assert!(!judged(&unheld).0);
    let held_elsewhere = tracker(
        Some(at("main", "c0")),
        &[
            ("a", "claim", claim(1), Some(at("work", "c0"))),
            ("b", "comment", comment(), Some(at("feat", "c1"))),
        ],
    );
    assert!(!judged(&held_elsewhere).0);
    let set_there = tracker(
        Some(at("main", "c0")),
        &[
            ("a", "claim", claim(1), Some(at("work", "c0"))),
            ("a", "set", retitle(), Some(at("feat", "c1"))),
        ],
    );
    assert!(!judged(&set_there).0);
}

/// The same branch at another commit, or the same commit under another branch's name, is another
/// tip: a holder who was there was not at the last one.
#[test]
fn a_holder_at_another_tip_was_not_at_the_last_one() {
    for claimed in [at("feat", "c0"), at("work", "c1")] {
        let st = tracker(
            Some(at("main", "c0")),
            &[
                ("a", "claim", claim(1), Some(claimed)),
                ("b", "comment", comment(), Some(at("feat", "c1"))),
            ],
        );
        assert!(!judged(&st).0);
    }
}

/// An issue nothing touched since it was made, or touched only where it was made, has no tip
/// since its create; nor has one whose last event names no branch (a detached HEAD) or no place.
#[test]
fn an_issue_touched_only_where_it_was_created_has_no_later_tip() {
    let untouched = tracker(Some(at("feat", "c0")), &[]);
    assert_eq!(judged(&untouched), (false, None));
    let there = tracker(
        Some(at("feat", "c0")),
        &[("a", "comment", comment(), Some(at("feat", "c0")))],
    );
    assert_eq!(judged(&there), (false, None));
    let detached = tracker(
        Some(at("feat", "c0")),
        &[(
            "a",
            "comment",
            comment(),
            Some(json!({"branch": null, "commit": "c1"})),
        )],
    );
    assert_eq!(judged(&detached), (false, None));
    let nowhere = tracker(None, &[("a", "comment", comment(), None)]);
    assert_eq!(judged(&nowhere), (false, None));
}
