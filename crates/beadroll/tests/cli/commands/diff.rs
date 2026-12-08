use beadroll_test_support::{Machine, code, git, parse_json};

use super::fixtures::{clone_mirror, create, machine, rust_machine};

#[test]
fn diff_sync_rejects_negative_limit_before_adoption() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "a");
    create(&a, &["Published before move"]);
    a.bead(["sync"]);

    let moved = clone_mirror(&sandbox, "moved-limit.git");
    let b = Machine::new(&sandbox, "b");
    git(
        ["remote", "set-url", "origin", moved.to_str().unwrap()],
        Some(b.checkout()),
    );

    let bad_limit = b.run(["diff", "--sync", "--limit", "-1", "--json"]);
    assert_eq!(code(&bad_limit), "VALIDATION");
    assert!(!b.home().join("moved.json").exists());
}

#[test]
fn diff_sync_reads_adopted_workspace_after_remote_move() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "a");
    let item = create(&a, &["Published before move"]);
    a.bead(["sync"]);

    let moved = clone_mirror(&sandbox, "moved-read.git");
    let b = Machine::new(&sandbox, "b");
    git(
        ["remote", "set-url", "origin", moved.to_str().unwrap()],
        Some(b.checkout()),
    );

    let diffed = b.bead(["diff", "--sync"]).unwrap();
    assert!(diffed["count"].as_i64().unwrap_or(0) >= 1, "{diffed:?}");
    assert!(
        diffed["issues_touched"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["id"].as_str() == Some(item.as_str())),
        "{diffed:?}"
    );
}

#[test]
fn diff_sync_fallback_counts_unpublished_on_adopted_workspace() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "a");
    create(&a, &["Published item"]);
    a.bead(["sync"]);

    let moved = clone_mirror(&sandbox, "moved-unpub.git");
    let b = crate::rust_only(&sandbox, "b");
    b.bead(["sync"]);
    let local = create(&b, &["Local offline work", "--offline"]);
    git(
        ["remote", "set-url", "origin", moved.to_str().unwrap()],
        Some(b.checkout()),
    );

    let diffed = b
        .cmd(["diff", "--sync", "--json"])
        .failpoints("fetch.result@nth(2)=error(REMOTE_UNREACHABLE);backoff@always=skip")
        .run();
    diffed.assert_ok();
    let diff_body = parse_json(&diffed.stdout).unwrap();
    assert!(
        diff_body["unpublished"].as_i64().unwrap_or(0) >= 1,
        "diff --sync fallback must finalize unpublished count against adopted workspace: {diff_body:?}"
    );
    assert!(
        diff_body["issues_touched"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["id"].as_str() == Some(local.as_str())),
        "{diff_body:?}"
    );
}

#[test]
fn diff_sync_keeps_adopted_workspace_when_retry_exchange_fails() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "a");
    let item = create(&a, &["Published before move"]);
    a.bead(["sync"]);

    let moved = clone_mirror(&sandbox, "moved-retry.git");
    let b = crate::rust_only(&sandbox, "b");
    b.bead(["sync"]);
    git(
        ["remote", "set-url", "origin", moved.to_str().unwrap()],
        Some(b.checkout()),
    );

    let diff_fallback = b
        .cmd(["diff", "--sync", "--json"])
        .failpoints("fetch.result@nth(2)=error(REMOTE_UNREACHABLE);backoff@always=skip")
        .run();
    diff_fallback.assert_ok();
    let diff_body = parse_json(&diff_fallback.stdout).unwrap();
    assert!(
        diff_body["sync_note"]
            .as_str()
            .is_some_and(|n| n.contains("REMOTE_UNREACHABLE")),
        "{diff_body:?}"
    );
    assert!(
        diff_body["issues_touched"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["id"].as_str() == Some(item.as_str())),
        "diff fallback must read the adopted workspace journal: {diff_body:?}"
    );
}

#[test]
fn diff_sync_preserves_fallback_details_and_propagates_fatal_errors() {
    let sandbox = crate::sandbox();
    let a = rust_machine(&sandbox, "a");
    create(&a, &["Local issue"]);

    let unreachable = a
        .cmd(["diff", "--sync", "--json"])
        .failpoints("fetch.result@always=error(REMOTE_UNREACHABLE);backoff@always=skip")
        .run();
    unreachable.assert_ok();
    let diff_body = parse_json(&unreachable.stdout).unwrap();
    let note = diff_body["sync_note"].as_str().unwrap();
    assert!(
        note.contains("REMOTE_UNREACHABLE") && note.contains("fetch.result"),
        "fallback sync_note must retain error details: {note}"
    );

    let fatal = a
        .cmd(["diff", "--sync", "--json"])
        .failpoints("fetch.result@always=error(FORMAT_UNSUPPORTED)")
        .run();
    assert_eq!(fatal.returncode(), 1, "{}", fatal.stdout);
    assert_eq!(code(&fatal), "FORMAT_UNSUPPORTED");
}

#[test]
fn diff_epic_includes_parent_removal_when_child_leaves_epic() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "a");
    let epic_a = create(&a, &["Epic A", "-t", "epic"]);
    let epic_b = create(&a, &["Epic B", "-t", "epic"]);
    let child = create(&a, &["Reparented child", "--parent", &epic_a]);
    let sub = create(&a, &["Sub-epic", "-t", "epic", "--parent", &epic_a]);
    let grandchild = create(&a, &["Detached grandchild", "--parent", &sub]);

    let baseline = a.bead(["diff", "--epic", &epic_a]).unwrap();
    let cursor = baseline["cursor"].as_str().unwrap().to_owned();

    a.bead(["update", &child, "--parent", &epic_b]).unwrap();
    a.bead(["dep", "remove", &grandchild, &sub, "--type", "parent-child"])
        .unwrap();

    let delta = a
        .bead(["diff", "--epic", &epic_a, "--since", &cursor])
        .unwrap();
    let events = delta["events"].as_array().unwrap();
    let removed_issues: Vec<(&str, &str)> = events
        .iter()
        .filter_map(|e| Some((e["issue"].as_str()?, e["op"].as_str()?)))
        .collect();
    assert!(
        removed_issues.contains(&(child.as_str(), "dep_remove")),
        "moving child to another epic must surface its dep_remove in diff --epic A: {delta:?}"
    );
    assert!(
        removed_issues.contains(&(grandchild.as_str(), "dep_remove")),
        "detaching grandchild from sub-epic under A must surface dep_remove in diff --epic A: {delta:?}"
    );
    assert!(
        !removed_issues.contains(&(child.as_str(), "dep_add")),
        "reparenting into Epic B must not leak Epic B dep_add into diff --epic A: {delta:?}"
    );
}
