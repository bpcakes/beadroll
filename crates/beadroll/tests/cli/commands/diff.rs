mod sync_and_errors;

use beadroll_core::json::{Format, Style, write};
use beadroll_test_support::{Gate, Json, Machine, beside, code, git, parse_json};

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

#[test]
fn diff_epic_keeps_pre_move_activity_and_excludes_post_move_activity() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "a");
    let epic_a = create(&a, &["Epic A", "-t", "epic"]);
    let epic_b = create(&a, &["Epic B", "-t", "epic"]);
    let child = create(&a, &["Moved child", "--parent", &epic_a]);
    let sub = create(&a, &["Moved sub-epic", "-t", "epic", "--parent", &epic_a]);
    let grandchild = create(&a, &["Grandchild", "--parent", &sub]);

    let baseline = a.bead(["diff", "--epic", &epic_a]).unwrap();
    let cursor = baseline["cursor"].as_str().unwrap().to_owned();

    a.bead(["comments", "add", &child, "comment while under epic A"]);
    a.bead(["update", &child, "--parent", &epic_b]).unwrap();
    a.bead(["comments", "add", &child, "comment after moving to epic B"]);

    a.bead(["comments", "add", &grandchild, "grandchild under epic A"]);
    a.bead(["update", &sub, "--parent", &epic_b]).unwrap();
    a.bead(["comments", "add", &grandchild, "grandchild under epic B"]);

    let delta = a
        .bead(["diff", "--epic", &epic_a, "--since", &cursor])
        .unwrap();
    let summaries: Vec<&str> = delta["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["summary"].as_str())
        .collect();
    assert!(
        summaries
            .iter()
            .any(|s| s.contains("comment while under epic A")),
        "pre-move comment on reparented child must appear in diff --epic A: {delta:?}"
    );
    assert!(
        summaries
            .iter()
            .any(|s| s.contains("grandchild under epic A")),
        "pre-move comment on grandchild under moved sub-epic must appear: {delta:?}"
    );
    assert!(
        !summaries
            .iter()
            .any(|s| s.contains("comment after moving to epic B")),
        "post-move comment on child under epic B must not appear in diff --epic A: {delta:?}"
    );
    assert!(
        !summaries
            .iter()
            .any(|s| s.contains("grandchild under epic B")),
        "post-move comment on grandchild under epic B must not appear: {delta:?}"
    );
}

fn forge_foreign_issue_key(a: &Machine, b: &Machine, key: &str) -> (String, String) {
    let events_dir = a.store().join("events");
    let machine_dir = std::fs::read_dir(&events_dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.is_dir())
        .unwrap();
    let segment = std::fs::read_dir(&machine_dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.extension().is_some_and(|ext| ext == "jsonl"))
        .unwrap();
    let rel = segment
        .strip_prefix(a.store())
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    let foreign = b.store().join(&rel);
    let raw = std::fs::read_to_string(&foreign).unwrap();
    let mut rows: Vec<Json> = raw.lines().map(|line| parse_json(line).unwrap()).collect();
    let forged = format!("{key}-forged");
    for row in &mut rows {
        if row["op"] == Json::from("create")
            && row["data"]["key"] == Json::from(key)
            && let Json::Object(obj) = row
            && let Some(Json::Object(data)) = obj.get_mut("data")
        {
            data.insert("key".into(), Json::from(forged.as_str()));
        }
    }
    let compact = Format {
        style: Style::Compact,
        ascii: true,
        sorted: false,
    };
    let rewritten: String = rows
        .iter()
        .map(|row| write(row, compact).unwrap() + "\n")
        .collect();
    std::fs::write(&foreign, rewritten).unwrap();
    (rel, forged)
}

#[test]
fn diff_sync_reports_forked_foreign_journal_replacement_and_key_rename() {
    let sandbox = crate::sandbox();
    let a = rust_machine(&sandbox, "a");
    let key = create(&a, &["Published issue"]);
    a.bead(["sync"]);
    let b = crate::rust_only(&sandbox, "b");
    b.bead(["sync"]);

    let (rel, forged) = forge_foreign_issue_key(&a, &b, &key);
    let cursor = b.bead(["prime"]).unwrap()["cursor"]
        .as_str()
        .unwrap()
        .to_owned();
    let diffed = b.bead(["diff", "--sync", "--since", &cursor]).unwrap();
    assert_eq!(diffed["count"].as_i64(), Some(0), "{diffed:?}");
    let note = diffed["sync_note"].as_str().unwrap();
    assert!(
        note.contains("1 renamed") && note.contains("1 forked journal(s) replaced"),
        "{diffed:?}"
    );
    assert_eq!(
        diffed["forked_journals"],
        Json::Array(vec![Json::from(rel)])
    );
    let renamed = diffed["renamed"].as_array().unwrap();
    assert!(
        renamed.iter().any(|r| {
            r["from"] == Json::from(forged.as_str()) && r["to"] == Json::from(key.as_str())
        }),
        "{diffed:?}"
    );
}

#[test]
fn diff_sync_preserves_fork_and_rename_on_uncertain_push_and_contended_retry() {
    let sandbox = crate::sandbox();
    let a = rust_machine(&sandbox, "a");
    let key = create(&a, &["Published issue"]);
    a.bead(["sync"]);
    let b = crate::rust_only(&sandbox, "b");
    b.bead(["sync"]);

    let (rel, forged) = forge_foreign_issue_key(&a, &b, &key);
    create(&b, &["Offline work requiring push", "--offline"]);
    let uncertain = b
        .cmd(["diff", "--sync", "--json"])
        .failpoints("push.reply=fail-reply;backoff@always=skip")
        .run();
    uncertain.assert_ok();
    let body = parse_json(&uncertain.stdout).unwrap();
    let note = body["sync_note"].as_str().unwrap();
    assert!(
        note.starts_with("Sync uncertain (REMOTE_UNREACHABLE):")
            && note.contains("1 renamed")
            && note.contains("1 forked journal(s) replaced"),
        "{body:?}"
    );
    assert_eq!(
        body["forked_journals"],
        Json::Array(vec![Json::from(rel.as_str())])
    );
    assert!(
        body["renamed"].as_array().unwrap().iter().any(|r| {
            r["from"] == Json::from(forged.as_str()) && r["to"] == Json::from(key.as_str())
        }),
        "{body:?}"
    );

    // Now test contended retry: pause b at push.before after round 1 replaces a fork,
    // advance origin from a so round 1 push is rejected, then confirm round 2 still reports the fork.
    b.bead(["sync"]);
    let (rel2, forged2) = forge_foreign_issue_key(&a, &b, &key);
    create(&b, &["Offline work hitting contention", "--offline"]);
    let gate = Gate::new(&sandbox, "diff-fork-retry");
    let failpoints = format!("{};backoff@always=skip", gate.at("push.before"));
    let (retried, met) = beside(
        || {
            b.cmd(["diff", "--sync", "--json"])
                .failpoints(&failpoints)
                .run()
        },
        |finished| {
            gate.meet(finished, || {
                create(&a, &["Concurrent remote push"]);
                a.bead(["sync"]);
            })
        },
    );
    assert!(met.is_some(), "diff --sync never reached push.before");
    retried.assert_ok();
    let retry_body = parse_json(&retried.stdout).unwrap();
    assert_eq!(
        retry_body["forked_journals"],
        Json::Array(vec![Json::from(rel2)])
    );
    assert!(
        retry_body["renamed"].as_array().unwrap().iter().any(|r| {
            r["from"] == Json::from(forged2.as_str()) && r["to"] == Json::from(key.as_str())
        }),
        "{retry_body:?}"
    );
}

#[test]
fn diff_epic_includes_incoming_dependency_changes_touching_subtree() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "a");
    let epic = create(&a, &["Epic", "-t", "epic"]);
    let child = create(&a, &["Child", "--parent", &epic]);
    let outside = create(&a, &["Outside"]);

    let baseline = a.bead(["diff", "--epic", &epic]).unwrap();
    let cursor = baseline["cursor"].as_str().unwrap().to_owned();

    a.bead(["dep", "add", &outside, &child]).unwrap();
    a.bead(["dep", "remove", &outside, &child]).unwrap();

    let delta = a
        .bead(["diff", "--epic", &epic, "--since", &cursor])
        .unwrap();
    let ops: Vec<(&str, &str)> = delta["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| Some((e["issue"].as_str()?, e["op"].as_str()?)))
        .collect();
    assert_eq!(
        ops,
        [
            (outside.as_str(), "dep_add"),
            (outside.as_str(), "dep_remove")
        ],
        "{delta:?}"
    );
}

#[test]
fn diff_sync_since_ahead_cursor_reports_transport_error_instead_of_validation() {
    let sandbox = crate::sandbox();
    let a = rust_machine(&sandbox, "a");
    let b = crate::rust_only(&sandbox, "b");
    let key = create(&a, &["Shared"]);
    a.bead(["sync"]);
    b.bead(["sync"]);

    b.bead(["comments", "add", &key, "peer event"]);
    let cursor_b = b.bead(["prime"]).unwrap()["cursor"]
        .as_str()
        .unwrap()
        .to_owned();

    let out = a
        .cmd(["diff", "--sync", "--since", &cursor_b, "--json"])
        .failpoints("fetch.result@always=error(REMOTE_UNREACHABLE);backoff@always=skip")
        .run();
    assert_eq!(out.returncode(), 1, "{}", out.stdout);
    assert_eq!(code(&out), "REMOTE_UNREACHABLE", "{}", out.stderr);
    let err = parse_json(&out.stderr).unwrap();
    assert_eq!(err["error"]["retryable"].as_bool(), Some(true), "{err:?}");
}
