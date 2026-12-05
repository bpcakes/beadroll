use beadroll_core::id::EventId;
use beadroll_core::state::{State, Tip};
use beadroll_test_support::events::{Event, id, state};
use beadroll_test_support::{Json, json};

fn at(branch: &str, commit: &str) -> Json {
    json!({"branch": branch, "commit": commit})
}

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

fn judged(st: &State) -> (bool, Option<Tip<'_>>) {
    let issue = st.issue(EventId::parse(&id(1)).unwrap()).unwrap();
    (
        issue.hydrated().unwrap().held_on_last_branch(),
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
    let st = tracker(
        Some(at("main", "c0")),
        &[
            ("a", "claim", claim(1), Some(at("work", "c1"))),
            ("b", "comment", comment(), Some(at("feat", "c1"))),
        ],
    );
    assert!(!judged(&st).0);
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
    let offline = json!({"mode": "offline", "generation": 1});
    let st = tracker(
        Some(at("main", "c0")),
        &[
            ("a", "claim", offline, Some(at("feat", "c0"))),
            ("a", "release", json!({}), Some(at("feat", "c1"))),
        ],
    );
    let issue = st.issue(EventId::parse(&id(1)).unwrap()).unwrap();
    assert!(issue.provisional_claims().is_empty());
    let last = Tip {
        branch: "feat",
        commit: "c1",
    };
    assert_eq!(judged(&st), (true, Some(last)));
}

#[test]
fn a_comment_counts_as_its_writers_whatever_author_it_states() {
    let claimed = tracker(
        Some(at("main", "c0")),
        &[("a", "claim", claim(1), Some(at("work", "c0")))],
    );
    let issue = claimed.issue(EventId::parse(&id(1)).unwrap()).unwrap();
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
