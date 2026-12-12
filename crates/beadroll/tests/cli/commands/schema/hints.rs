use beadroll_test_support::{Json, code, parse_json};

use super::super::fixtures::machine;

#[test]
fn ownership_hints_stay_conceptual_and_carry_issue_identity_in_details() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "quote-hints");
    let export = sandbox.root().join("hostile-keys.jsonl");
    let lines = [
        r#"{"id":"bad; $(id)","title":"Shell key","status":"open","priority":2,"issue_type":"task","created_at":"2026-01-01T00:00:00Z","updated_at":"2026-01-01T00:00:00Z","created_by":"seed"}"#,
        r#"{"id":"-leading","title":"Dash key","status":"open","priority":2,"issue_type":"task","created_at":"2026-01-01T00:00:01Z","updated_at":"2026-01-01T00:00:01Z","created_by":"seed"}"#,
    ];
    std::fs::write(&export, format!("{}\n", lines.join("\n"))).unwrap();
    a.bead(["import", &export.to_string_lossy()]).unwrap();

    a.cmd(["claim", "--", "bad; $(id)", "-leading"])
        .thread("thr-one")
        .json()
        .unwrap();

    let foreign = a
        .cmd(["close", "--json", "--", "bad; $(id)"])
        .thread("thr-two")
        .run();
    assert_eq!(foreign.returncode(), 1, "{}", foreign.stderr);
    assert_eq!(code(&foreign), "CLAIMED_BY_OTHER");
    let foreign_err = parse_json(&foreign.stderr).unwrap();
    let foreign_hint = foreign_err["error"]["hint"].as_str().unwrap();
    assert!(
        foreign_hint.contains("`bead takeover`") && !foreign_hint.contains("bad; $(id)"),
        "{foreign_hint}"
    );
    assert_eq!(
        foreign_err["error"]["details"]["issue"].as_str(),
        Some("bad; $(id)")
    );
    assert!(foreign_err["error"]["details"]["uid"].as_str().is_some());

    let same_agent = a
        .cmd(["claim", "--json", "--", "-leading"])
        .thread("thr-two")
        .run();
    assert_eq!(same_agent.returncode(), 1, "{}", same_agent.stderr);
    assert_eq!(code(&same_agent), "ALREADY_CLAIMED");
    let same_err = parse_json(&same_agent.stderr).unwrap();
    let same_hint = same_err["error"]["hint"].as_str().unwrap();
    assert!(
        same_hint.contains("`bead takeover`")
            && same_hint.contains("same task, new session")
            && !same_hint.contains("-leading"),
        "{same_hint}"
    );
    assert_eq!(
        same_err["error"]["details"]["issue"].as_str(),
        Some("-leading")
    );
    assert_eq!(
        same_err["error"]["details"]["same_agent_other_thread"],
        Json::Bool(true)
    );
    assert!(same_err["error"]["details"]["uid"].as_str().is_some());
}

#[test]
fn status_conflict_hint_stays_conceptual_and_carries_issue_identity_in_details() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "sc-a");
    let export = sandbox.root().join("sc-hostile.jsonl");
    let line = r#"{"id":"bad; $(id)","title":"Disputed","status":"open","priority":2,"issue_type":"task","created_at":"2026-01-01T00:00:00Z","updated_at":"2026-01-01T00:00:00Z","created_by":"seed"}"#;
    std::fs::write(&export, format!("{line}\n")).unwrap();
    a.bead(["import", &export.to_string_lossy()]).unwrap();

    let b = beadroll_test_support::Machine::new(&sandbox, "sc-b");
    b.bead(["sync"]).unwrap();
    a.bead([
        "update",
        "--offline",
        "--status",
        "blocked",
        "--",
        "bad; $(id)",
    ])
    .unwrap();
    b.bead([
        "update",
        "--offline",
        "--status",
        "deferred",
        "--",
        "bad; $(id)",
    ])
    .unwrap();
    a.bead(["sync"]).unwrap();
    b.bead(["sync"]).unwrap();

    let conflict = b.run(["claim", "--json", "--", "bad; $(id)"]);
    assert_eq!(conflict.returncode(), 1, "{}", conflict.stderr);
    assert_eq!(code(&conflict), "STATUS_CONFLICT");
    let err = parse_json(&conflict.stderr).unwrap();
    let hint = err["error"]["hint"].as_str().unwrap();
    assert!(
        hint.contains("`bead show`")
            && hint.contains("`bead resolve`")
            && !hint.contains("bad; $(id)"),
        "{hint}"
    );
    assert_eq!(
        err["error"]["details"]["issue"].as_str(),
        Some("bad; $(id)")
    );
    assert!(err["error"]["details"]["uid"].as_str().is_some());
}

#[test]
fn error_hints_qualify_workspace_mismatch_unresolved_remote_and_unreachable_recovery() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "hint-contracts");
    let schema = a.bead(["schema"]).unwrap();
    let errors = schema["error_codes"].as_array().unwrap();
    let find_err = |wanted: &str| {
        errors
            .iter()
            .find(|e| e["code"].as_str() == Some(wanted))
            .unwrap_or_else(|| panic!("missing {wanted}"))
    };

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
    assert_eq!(unreachable.returncode(), 1, "{}", unreachable.stderr);
    assert_eq!(code(&unreachable), "REMOTE_UNREACHABLE");
    let err = parse_json(&unreachable.stderr).unwrap();
    assert_eq!(err["error"]["retryable"], Json::Bool(true), "{err:?}");
    let hint = err["error"]["hint"].as_str().unwrap();
    assert!(
        hint.contains("retry the same command")
            && !hint.contains("--offline")
            && !hint.contains("bead sync"),
        "{hint}"
    );
}
