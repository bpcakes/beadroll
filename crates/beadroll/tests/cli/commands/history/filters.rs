use beadroll_test_support::code;

use super::super::fixtures::{create, machine};

#[test]
fn log_by_excludes_null_actor_fields() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "a");
    create(&a, &["Actor filter check"]);

    let by_none = a.bead(["log", "--by", "none"]).unwrap();
    assert!(
        by_none.as_array().unwrap().is_empty(),
        "null actor fields must not match 'none': {by_none:?}"
    );
}

#[test]
fn log_cursor_delta_returns_empty_then_verbose_summary_and_commit() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "a");
    let issue = create(&a, &["Cursor delta target"]);

    let cursor = a.bead(["prime"]).unwrap()["cursor"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        a.bead(["log", "--since", &cursor])
            .unwrap()
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert!(
        a.bead(["log", "-v", "--since", &cursor])
            .unwrap()
            .as_array()
            .unwrap()
            .is_empty()
    );

    a.bead(["comments", "add", &issue, "delta check"]);
    let rows = a.bead(["log", "-v", "--since", &cursor]).unwrap();
    let entries = rows.as_array().unwrap();
    assert_eq!(entries.len(), 1, "{entries:?}");
    assert!(
        entries[0]["summary"]
            .as_str()
            .is_some_and(|s| s.contains("delta check")),
        "{entries:?}"
    );
    assert!(
        entries[0].get("commit").is_some(),
        "verbose log must always include commit key: {entries:?}"
    );
}

#[test]
fn log_by_matches_actor_components_exactly_case_insensitively() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "a");
    let issue = create(&a, &["Actor filter exactness"]);

    a.cmd(["comments", "add", &issue, "from ann"])
        .env("BEAD_ACTOR", "ann")
        .json()
        .unwrap();
    a.cmd(["comments", "add", &issue, "from joann"])
        .env("BEAD_ACTOR", "joann")
        .json()
        .unwrap();
    a.cmd(["comments", "add", &issue, "from thr-1"])
        .thread("thr-1")
        .json()
        .unwrap();
    a.cmd(["comments", "add", &issue, "from thr-10"])
        .thread("thr-10")
        .json()
        .unwrap();

    for filter in ["ann", "ANN"] {
        let rows = a
            .bead(["log", "-v", "--by", filter, "--op", "comment"])
            .unwrap();
        let entries = rows.as_array().unwrap();
        assert_eq!(entries.len(), 1, "--by {filter}: {entries:?}");
        assert_eq!(entries[0]["name"].as_str(), Some("ann"));
    }

    let joann = a
        .bead(["log", "-v", "--by", "joann", "--op", "comment"])
        .unwrap();
    assert_eq!(joann.as_array().unwrap().len(), 1, "{joann:?}");
    assert_eq!(joann[0]["name"].as_str(), Some("joann"));

    for filter in ["thr-1", "codex:thr-1"] {
        let rows = a
            .bead(["log", "-v", "--by", filter, "--op", "comment"])
            .unwrap();
        let entries = rows.as_array().unwrap();
        assert_eq!(entries.len(), 1, "--by {filter}: {entries:?}");
        assert_eq!(entries[0]["thread"].as_str(), Some("thr-1"));
    }
}

#[test]
fn log_parses_timestamp_cutoffs_and_matches_canonical_actor_labels() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "a");
    let key = create(&a, &["Log target"]);
    a.bead(["comments", "add", &key, "noted"]);

    let actor = a.bead(["prime"]).unwrap()["actor"]
        .as_str()
        .unwrap()
        .to_owned();
    let by_canonical = a.bead(["log", &key, "--by", &actor]).unwrap();
    let rows = by_canonical.as_array().unwrap();
    assert!(!rows.is_empty(), "canonical actor {actor} should match");

    let last = rows.last().unwrap();
    let at = last["at"].as_str().unwrap();
    let whole_second = format!("{}Z", &at[..19]);
    let at_whole = a.bead(["log", &key, "--since", &whole_second]).unwrap();
    assert!(
        at_whole
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["event"] == last["event"]),
        "whole-second cutoff {whole_second} must include subsecond event {at}"
    );
    let bad_since = a.run(["log", "--since", "not-a-timestamp", "--json"]);
    assert_eq!(code(&bad_since), "VALIDATION");
}

#[test]
fn log_rejects_empty_op_selection() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "a");
    create(&a, &["Op filter target"]);

    for raw in [",", "", " , "] {
        let out = a.run(["log", "--op", raw, "--json"]);
        assert_eq!(code(&out), "VALIDATION", "--op {raw:?}: {}", out.stdout);
    }
}
