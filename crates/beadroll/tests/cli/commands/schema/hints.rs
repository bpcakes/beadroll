use beadroll_test_support::{Json, Machine, json, json_find, path_text};

use super::super::fixtures::{machine, record};
use crate::fixtures::error_document;

const SHELL_KEY: &str = "bad; $(id)";

#[track_caller]
fn assert_issue_hint(document: &Json, issue: &str, guidance: &[&str]) {
    let error = &document["error"];
    let hint = error["hint"].as_str().unwrap();
    for &phrase in guidance {
        assert!(hint.contains(phrase), "missing {phrase:?} in {hint:?}");
    }
    assert!(!hint.contains(issue), "{hint}");
    assert_eq!(error["details"]["issue"].as_str(), Some(issue));
    assert!(error["details"]["uid"].as_str().is_some(), "{error:?}");
}

#[test]
fn ownership_hints_stay_conceptual_and_carry_issue_identity_in_details() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "quote-hints");
    let later = "2026-01-01T00:00:01Z";
    let export = sandbox.records(
        "hostile-keys.jsonl",
        &[
            record(SHELL_KEY, "Shell key", json!({})),
            record(
                "-leading",
                "Dash key",
                json!({"created_at": later, "updated_at": later}),
            ),
        ],
    );
    a.bead(["import", path_text(&export)]).unwrap();

    a.cmd(["claim", "--", SHELL_KEY, "-leading"])
        .thread("thr-one")
        .json()
        .unwrap();

    let foreign = a
        .cmd(["close", "--json", "--", SHELL_KEY])
        .thread("thr-two")
        .run();
    let foreign_err = error_document(&foreign, "CLAIMED_BY_OTHER");
    assert_issue_hint(&foreign_err, SHELL_KEY, &["`bead takeover`"]);

    let same_agent = a
        .cmd(["claim", "--json", "--", "-leading"])
        .thread("thr-two")
        .run();
    let same_err = error_document(&same_agent, "ALREADY_CLAIMED");
    assert_issue_hint(
        &same_err,
        "-leading",
        &["`bead takeover`", "same task, new session"],
    );
    assert_eq!(
        same_err["error"]["details"]["same_agent_other_thread"],
        Json::Bool(true)
    );
}

#[test]
fn status_conflict_hint_stays_conceptual_and_carries_issue_identity_in_details() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "sc-a");
    let export = sandbox.records(
        "sc-hostile.jsonl",
        &[record(SHELL_KEY, "Disputed", json!({}))],
    );
    a.bead(["import", path_text(&export)]).unwrap();

    let b = Machine::new(&sandbox, "sc-b");
    b.bead(["sync"]).unwrap();
    for (peer, status) in [(&a, "blocked"), (&b, "deferred")] {
        peer.bead(["update", "--offline", "--status", status, "--", SHELL_KEY])
            .unwrap();
    }
    a.bead(["sync"]).unwrap();
    b.bead(["sync"]).unwrap();

    let conflict = b.run(["claim", "--json", "--", SHELL_KEY]);
    let err = error_document(&conflict, "STATUS_CONFLICT");
    assert_issue_hint(&err, SHELL_KEY, &["`bead show`", "`bead resolve`"]);
}

#[test]
fn error_hints_qualify_workspace_mismatch_unresolved_remote_and_unreachable_recovery() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "hint-contracts");
    let schema = a.bead(["schema"]).unwrap();
    let find_err = |wanted: &str| json_find(&schema["error_codes"], "code", wanted);

    let mismatch = find_err("WORKSPACE_MISMATCH")["recovery"].as_str().unwrap();
    assert!(
        mismatch.contains("verify") && mismatch.contains("BEAD_WORKSPACE"),
        "{mismatch}"
    );
    let unresolved = find_err("UNRESOLVED")["recovery"].as_str().unwrap();
    assert!(unresolved.contains("--remote"), "{unresolved}");
    let format_desc = find_err("FORMAT_UNSUPPORTED")["description"]
        .as_str()
        .unwrap();
    assert!(format_desc.contains("unsupported"), "{format_desc}");
    let fork_desc = find_err("JOURNAL_FORK")["description"].as_str().unwrap();
    assert!(
        fork_desc.contains("chain") && fork_desc.contains("published"),
        "{fork_desc}"
    );

    let prime = a.run(["prime"]);
    prime.assert_ok();
    let retryable_line = prime
        .stdout
        .lines()
        .find(|line| line.contains("Retryable"))
        .expect("prime Retryable line");
    assert!(
        retryable_line.contains("retry the same command") && !retryable_line.contains("bead sync"),
        "{retryable_line}"
    );

    let missing_remote = sandbox.root().join("no-such-remote.git");
    let unreachable = a.run([
        "sync",
        "--remote",
        &missing_remote.to_string_lossy(),
        "--json",
    ]);
    let err = error_document(&unreachable, "REMOTE_UNREACHABLE");
    assert_eq!(err["error"]["retryable"], Json::Bool(true), "{err:?}");
    let hint = err["error"]["hint"].as_str().unwrap();
    assert!(
        hint.contains("retry the same command")
            && !hint.contains("--offline")
            && !hint.contains("bead sync"),
        "{hint}"
    );
}
