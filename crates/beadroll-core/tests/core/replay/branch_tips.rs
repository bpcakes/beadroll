use beadroll_core::projection::{decode_state, project};
use beadroll_core::state::{ClaimLocation, State, Tip, WorkTip};
use beadroll_test_support::events::{id, journal, state, uid};
use beadroll_test_support::{Json, json};

use super::builders::tips::{
    at, base_events, claim_online as claim, created_at, event, offline, placed,
};

fn tracker(created: Option<Json>, later: &[(&str, &str, Json, Option<Json>)]) -> State {
    let mut events = created_at(created);
    for (n, (thread, op, data, place)) in (2u64..).zip(later) {
        let next = event(n, "a", thread, &[n - 1], op, data.clone());
        events.push(placed(next, place.clone()));
    }
    state(&events)
}

fn judged(st: &State) -> (bool, Option<Tip<'_>>) {
    let issue = st.issue(uid(1)).unwrap();
    (
        issue.hydrated().unwrap().held_on_last_branch(),
        issue.tip_since_created(),
    )
}

fn comment() -> Json {
    json!({"text": "progress"})
}

fn retitle() -> Json {
    json!({"fields": {"title": "two"}})
}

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

#[test]
fn an_event_by_someone_who_never_held_it_shows_no_holder_there() {
    let unheld = tracker(
        Some(at("main", "c0")),
        &[("b", "comment", comment(), Some(at("feat", "c1")))],
    );
    assert!(!judged(&unheld).0);
    let set_there = tracker(
        Some(at("main", "c0")),
        &[
            ("a", "claim", claim(1), Some(at("work", "c0"))),
            ("a", "set", retitle(), Some(at("feat", "c1"))),
        ],
    );
    assert!(!judged(&set_there).0);
}

#[test]
fn a_holder_on_the_last_branch_at_another_commit_was_there() {
    let last = Tip {
        branch: "feat",
        commit: "c1",
    };
    let after_claim: [(&str, &str, Json); 3] = [
        ("a", "release", json!({"claim": (id(2))})),
        ("a", "set", retitle()),
        ("b", "comment", comment()),
    ];
    for (thread, op, data) in after_claim {
        let st = tracker(
            Some(at("main", "c0")),
            &[
                ("a", "claim", claim(1), Some(at("feat", "c0"))),
                (thread, op, data, Some(at("feat", "c1"))),
            ],
        );
        assert_eq!(judged(&st), (true, Some(last)), "{op}");
    }
    let noted = tracker(
        Some(at("main", "c0")),
        &[
            ("a", "claim", claim(1), Some(at("work", "c0"))),
            ("a", "comment", comment(), Some(at("feat", "c0"))),
            ("b", "set", retitle(), Some(at("feat", "c1"))),
        ],
    );
    assert_eq!(judged(&noted), (true, Some(last)));
}

#[test]
fn a_holder_on_another_branch_was_not_on_the_last_one() {
    for commit in ["c0", "c1"] {
        let st = tracker(
            Some(at("main", "c0")),
            &[
                ("a", "claim", claim(1), Some(at("work", commit))),
                ("b", "comment", comment(), Some(at("feat", "c1"))),
            ],
        );
        assert!(!judged(&st).0, "{commit}");
    }
    let touched_twice = tracker(
        Some(at("main", "c0")),
        &[
            ("a", "claim", claim(1), Some(at("work", "c0"))),
            ("b", "comment", comment(), Some(at("feat", "c0"))),
            ("b", "comment", comment(), Some(at("feat", "c1"))),
        ],
    );
    assert!(!judged(&touched_twice).0);
}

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

#[test]
fn a_released_offline_claim_still_shows_its_holder_on_the_branch() {
    let st = tracker(
        Some(at("main", "c0")),
        &[
            ("a", "claim", offline(), Some(at("feat", "c0"))),
            ("a", "release", json!({}), Some(at("feat", "c1"))),
        ],
    );
    let issue = st.issue(uid(1)).unwrap();
    assert!(issue.provisional_claims().is_empty());
    let last = Tip {
        branch: "feat",
        commit: "c1",
    };
    assert_eq!(judged(&st), (true, Some(last)));
}

#[test]
fn new_provisional_work_leaves_the_previous_release_and_peer_tips_alone() {
    for (op, data) in [("comment", comment()), ("set", retitle())] {
        let st = tracker(
            None,
            &[
                ("a", "claim", offline(), Some(at("feat", "old"))),
                ("a", "release", json!({}), None),
                ("a", "comment", comment(), Some(json!({"branch": "feat"}))),
                ("a", "claim", offline(), Some(at("feat", "new"))),
                ("b", "claim", offline(), Some(at("feat", "peer"))),
                ("a", op, data, Some(at("feat", "next"))),
                ("a", "set", retitle(), Some(at("feat", ""))),
            ],
        );
        let issue = st.issue(uid(1)).unwrap();
        assert!(st.integrity().is_empty());
        assert_eq!(issue.released_work_tip().unwrap().commit, "old");
        assert_eq!(issue.provisional_work_tip(uid(5)).unwrap().commit, "next");
        assert_eq!(issue.provisional_work_tip(uid(6)).unwrap().commit, "peer");
    }
}

#[test]
fn a_comment_counts_as_its_writers_whatever_author_it_states() {
    let claimed = tracker(
        Some(at("main", "c0")),
        &[("a", "claim", claim(1), Some(at("work", "c0")))],
    );
    let issue = claimed.issue(uid(1)).unwrap();
    let holder = issue.claim().unwrap().owner.to_string();
    let posing = json!({"text": "progress", "author": (holder.as_str())});
    let posed = tracker(
        Some(at("main", "c0")),
        &[
            ("a", "claim", claim(1), Some(at("work", "c0"))),
            ("b", "comment", posing, Some(at("feat", "c1"))),
        ],
    );
    assert!(!judged(&posed).0);
    let renamed = json!({"text": "progress", "author": "someone else"});
    let own = tracker(
        Some(at("main", "c0")),
        &[
            ("a", "claim", claim(1), Some(at("work", "c0"))),
            ("a", "comment", renamed, Some(at("feat", "c1"))),
        ],
    );
    assert!(judged(&own).0);
}

#[test]
fn holder_work_tip_ignores_non_holder_events_and_advances_for_holder_on_same_branch() {
    let st = tracker(
        Some(at("main", "m0")),
        &[
            ("a", "claim", claim(1), Some(at("feat", "c0"))),
            ("b", "comment", comment(), Some(at("main", "m1"))),
            ("b", "set", retitle(), Some(at("main", "m2"))),
            ("b", "set", retitle(), Some(at("feat", "stale"))),
            ("b", "comment", comment(), Some(at("feat", "divergent"))),
        ],
    );
    let issue = st.issue(uid(1)).unwrap();
    assert_eq!(issue.where_branch().as_deref(), Some("feat"));
    assert_eq!(
        issue.confirmed_work_tip(),
        Some(WorkTip {
            branch: Some("feat"),
            commit: "c0",
        })
    );
    assert_eq!(
        issue.confirmed_location(),
        Some(ClaimLocation::Branched {
            branch: "feat",
            commit: Some("c0"),
        })
    );

    let advanced = tracker(
        Some(at("main", "m0")),
        &[
            ("a", "claim", claim(1), Some(at("feat", "c0"))),
            ("a", "set", retitle(), Some(at("feat", "c1"))),
            ("b", "comment", comment(), Some(at("main", "m1"))),
        ],
    );
    assert_eq!(
        advanced.issue(uid(1)).unwrap().confirmed_work_tip(),
        Some(WorkTip {
            branch: Some("feat"),
            commit: "c1",
        })
    );

    let returned = tracker(
        Some(at("main", "m0")),
        &[
            ("a", "claim", claim(1), Some(at("feat", "c0"))),
            (
                "a",
                "release",
                json!({"claim": (id(2))}),
                Some(at("feat", "c1")),
            ),
            ("b", "comment", comment(), Some(at("main", "m1"))),
            ("a", "comment", comment(), Some(at("main", "m2"))),
        ],
    );
    assert_eq!(
        returned.issue(uid(1)).unwrap().released_work_tip(),
        Some(WorkTip {
            branch: Some("main"),
            commit: "m2",
        })
    );
}

#[test]
fn holder_work_tip_tracks_detached_head_without_non_holder_clobber() {
    let detached = |commit: &str| json!({"branch": null, "commit": commit});
    let st = tracker(
        Some(at("main", "m0")),
        &[
            ("a", "claim", claim(1), Some(detached("d1"))),
            ("b", "comment", comment(), Some(detached("d2"))),
        ],
    );
    let issue = st.issue(uid(1)).unwrap();
    assert_eq!(
        issue.confirmed_work_tip(),
        Some(WorkTip {
            branch: None,
            commit: "d1",
        })
    );
    assert_eq!(
        issue.confirmed_location(),
        Some(ClaimLocation::Detached { commit: "d1" })
    );

    let moved = tracker(
        Some(at("main", "m0")),
        &[
            ("a", "claim", claim(1), Some(at("feat/wip", "c1"))),
            ("a", "comment", comment(), Some(detached("d3"))),
        ],
    );
    let moved_issue = moved.issue(uid(1)).unwrap();
    assert_eq!(
        moved_issue.confirmed_work_tip_since_created(),
        Some(WorkTip {
            branch: None,
            commit: "d3",
        })
    );
    assert_eq!(
        moved_issue.confirmed_location(),
        Some(ClaimLocation::Detached { commit: "d3" })
    );
}

#[test]
fn holder_work_tip_ignores_superseded_holder_and_clears_on_reopen() {
    let takeover = json!({
        "mode": "online",
        "generation": 2,
        "takeover": (id(2)),
        "reason": "continuing",
    });
    let st = tracker(
        Some(at("main", "m0")),
        &[
            ("a", "claim", claim(1), Some(at("feat/a", "c1"))),
            ("b", "claim", takeover, Some(at("feat/b", "c2"))),
            ("a", "comment", comment(), Some(at("main", "m1"))),
        ],
    );
    assert_eq!(
        st.issue(uid(1)).unwrap().holder_work_tip(),
        Some(WorkTip {
            branch: Some("feat/b"),
            commit: "c2",
        })
    );

    let reopened = tracker(
        Some(at("main", "m0")),
        &[
            ("a", "claim", claim(1), Some(at("feat/a", "c1"))),
            (
                "a",
                "close",
                json!({"claim": (id(2)), "reason": "done"}),
                Some(at("feat/a", "c1")),
            ),
            (
                "a",
                "reopen",
                json!({"reason": "needs more"}),
                Some(at("main", "m1")),
            ),
        ],
    );
    assert_eq!(reopened.issue(uid(1)).unwrap().holder_work_tip(), None);
}

#[test]
fn holder_work_tip_round_trips_in_outline_projection_without_texts() {
    let mut events = base_events();
    events.push(placed(
        event(2, "a", "a", &[1], "claim", claim(1)),
        Some(at("feat/work", "c1")),
    ));
    events.push(placed(
        event(3, "a", "b", &[2], "comment", comment()),
        Some(at("main", "m1")),
    ));
    let projected = project(journal(&events)).unwrap();
    let (encoded, _) = projected.encode(0);
    let outline = decode_state(&encoded.state).unwrap();
    let issue = outline.issue(uid(1)).unwrap();
    assert!(!issue.texts().here());
    assert_eq!(
        issue.holder_work_tip(),
        Some(WorkTip {
            branch: Some("feat/work"),
            commit: "c1",
        })
    );
    assert_eq!(
        issue.holder_work_tip_since_created(),
        Some(WorkTip {
            branch: Some("feat/work"),
            commit: "c1",
        })
    );
}
