use beadroll_core::event::Field;
use beadroll_core::replay::replay;
use beadroll_test_support::events::{Event, id, journal};
use beadroll_test_support::{Json, json};

use crate::fixtures::{chained, init};

fn actor(machine: &str) -> Json {
    json!({"agent": "codex", "thread": (format!("{machine}-t"))})
}

fn created(key: &str, title: &str) -> [Json; 2] {
    [
        init(1).actor(actor("a")).json(),
        chained(2, "create")
            .actor(actor("a"))
            .data(json!({"key": key, "fields": {"title": title}}))
            .json(),
    ]
}

#[test]
fn malformed_payloads_are_scoped_and_reported() {
    let [init, create] = created("ex-ok", "fine");
    let uid = id(2);
    let all = [
        init,
        create,
        chained(3, "create")
            .actor(actor("a"))
            .data(json!({"fields": {"title": "no key"}}))
            .json(),
        chained(4, "dep_add")
            .actor(actor("a"))
            .issue(&uid)
            .data(json!({"type": "blocks"}))
            .json(),
        chained(5, "comment")
            .actor(actor("a"))
            .issue(&uid)
            .data(json!({"text": "x"}))
            .json(),
        chained(6, "set")
            .actor(json!(["list"]))
            .issue(&uid)
            .data(json!({"fields": {"title": "bad actor"}}))
            .json(),
    ];
    let st = replay(journal(&all)).unwrap();
    let issue = st.issue_named(&uid).unwrap();
    assert_eq!(
        issue.hydrated().unwrap().field(Field::Title),
        Some(&Json::from("fine"))
    );
    assert_eq!(issue.hydrated().unwrap().comments().len(), 1);
    let mut problems: Vec<String> = st
        .integrity()
        .iter()
        .map(|row| row.problem.chars().take(6).collect())
        .collect();
    problems.sort();
    assert_eq!(problems, ["actor ", "create", "dep_ad"]);
}

#[test]
fn an_ignored_newer_format_event_cannot_change_ownership() {
    let [init, create] = created("ex-1", "t");
    let uid = id(2);
    let claim = id(3);
    let all = [
        init,
        create,
        chained(3, "claim")
            .actor(actor("a"))
            .issue(&uid)
            .data(json!({"mode": "online", "generation": 1}))
            .json(),
        chained(4, "claim")
            .replica("b")
            .actor(actor("b"))
            .issue(&uid)
            .with("v", Json::from(2))
            .data(json!({"mode": "online", "generation": 2, "takeover": (claim.as_str()), "reason": "future"}))
            .json(),
        Event::new(&id(5), "close")
            .actor(actor("a"))
            .deps(&[&claim])
            .issue(&uid)
            .data(json!({"claim": (claim.as_str()), "reason": "done"}))
            .json(),
    ];
    let st = replay(journal(&all)).unwrap();
    let issue = st.issue_named(&uid).unwrap();
    assert_eq!(issue.status(), "closed");
    assert!(issue.claim().is_none());
    assert!(issue.hydrated().unwrap().stale().is_empty());
    let problems: Vec<String> = st
        .integrity()
        .iter()
        .map(|row| row.problem.chars().take(12).collect())
        .collect();
    assert_eq!(problems, ["event format"]);
}
