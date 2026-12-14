use beadroll_test_support::code;

use crate::commands::fixtures::local_tracker;

#[test]
fn log_by_excludes_null_actor_fields() {
    let (_sandbox, a) = local_tracker("a");
    a.create("Actor filter check");

    let by_none = a.expect_json(["log", "--by", "none"]);
    assert!(
        by_none.as_array().unwrap().is_empty(),
        "null actor fields must not match 'none': {by_none:?}"
    );
}

#[test]
fn log_cursor_delta_returns_empty_then_verbose_summary_and_commit() {
    let (_sandbox, a) = crate::tracker("a");
    let issue = a.create("Cursor delta target");

    let cursor = a.expect_json(["prime"])["cursor"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        a.expect_json(["log", "--since", &cursor])
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert!(
        a.expect_json(["log", "-v", "--since", &cursor])
            .as_array()
            .unwrap()
            .is_empty()
    );

    a.bead(["comments", "add", &issue, "delta check"]);
    let rows = a.expect_json(["log", "-v", "--since", &cursor]);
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
    let (_sandbox, a) = local_tracker("a");
    let issue = a.create("Actor filter exactness");

    for name in ["ann", "joann"] {
        a.cmd(["comments", "add", &issue, &format!("from {name}")])
            .env("BEAD_ACTOR", name)
            .expect_json();
    }
    for thread in ["thr-1", "thr-10"] {
        a.cmd(["comments", "add", &issue, &format!("from {thread}")])
            .thread(thread)
            .expect_json();
    }

    for (filter, field, expected) in [
        ("ann", "name", "ann"),
        ("ANN", "name", "ann"),
        ("joann", "name", "joann"),
        ("thr-1", "thread", "thr-1"),
        ("codex:thr-1", "thread", "thr-1"),
    ] {
        let rows = a.expect_json(["log", "-v", "--by", filter, "--op", "comment"]);
        let entries = rows.as_array().unwrap();
        assert_eq!(entries.len(), 1, "--by {filter}: {entries:?}");
        assert_eq!(entries[0][field].as_str(), Some(expected), "--by {filter}");
    }
}

#[test]
fn log_parses_timestamp_cutoffs_and_matches_canonical_actor_labels() {
    let (_sandbox, a) = local_tracker("a");
    let key = a.create("Log target");
    a.bead(["comments", "add", &key, "noted"]);

    let actor = a.expect_json(["prime"])["actor"]
        .as_str()
        .unwrap()
        .to_owned();
    let by_canonical = a.expect_json(["log", &key, "--by", &actor]);
    let rows = by_canonical.as_array().unwrap();
    assert!(!rows.is_empty(), "canonical actor {actor} should match");

    let last = rows.last().unwrap();
    let at = last["at"].as_str().unwrap();
    let whole_second = format!("{}Z", &at[..19]);
    let at_whole = a.expect_json(["log", &key, "--since", &whole_second]);
    assert!(
        at_whole
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["event"] == last["event"]),
        "whole-second cutoff {whole_second} must include subsecond event {at}"
    );
    let bad_since = a.run_json(["log", "--since", "not-a-timestamp"]);
    bad_since.assert_error_code("VALIDATION");
}

#[test]
fn log_rejects_empty_op_selection() {
    let (_sandbox, a) = local_tracker("a");
    a.create("Op filter target");

    for raw in [",", "", " , "] {
        let out = a.run_json(["log", "--op", raw]);
        assert_eq!(code(&out), "VALIDATION", "--op {raw:?}: {}", out.stdout);
    }
}
