use beadroll_test_support::events::Event;
use beadroll_test_support::{Gate, Json, Machine, Run, Sandbox, beside, code, json};

use super::fixtures::races::{
    NO_PUBLISH, during_sibling_sync, fetch_without_publishing, publish_key_collision,
    publish_losing_close, renumbered_key,
};
use super::fixtures::{machine, rust_machine, workspace_dir, write_segment};

fn disputed_status(sandbox: &Sandbox, title: &str, reason: &str) -> (Machine, String) {
    let a = rust_machine(sandbox, "a");
    let b = Machine::new(sandbox, "b");
    let key = a.create(title);
    a.bead(["claim", &key]).unwrap();
    b.bead(["sync"]).unwrap();

    b.bead(["update", &key, "--status", "blocked", "--force"])
        .unwrap();
    a.bead(["update", &key, "--status", "deferred", "--offline"])
        .unwrap();
    fetch_without_publishing(&a);
    b.bead(["takeover", &key, "-r", reason]).unwrap();
    (a, key)
}

fn resolve_closed(key: &str) -> [&str; 7] {
    [
        "resolve", key, "--field", "status", "--value", "closed", "--json",
    ]
}

fn assert_superseded_with_warning(resolved: &Run) {
    let body = resolved.assert_json();
    assert!(body["superseded"].as_str().is_some(), "{body:?}");
    assert!(body["publish_warning"].as_str().is_some(), "{body:?}");
}

#[test]
fn resolve_reports_superseded_even_when_push_fails_after_merge() {
    let sandbox = crate::sandbox();
    let (a, key) = disputed_status(&sandbox, "Disputed task", "peer took over");

    let resolved = a.cmd(resolve_closed(&key)).failpoints(NO_PUBLISH).run();
    assert_superseded_with_warning(&resolved);
}

fn dispute_type(a: &Machine, b: &Machine, key: &str) {
    a.bead(["update", key, "--type", "bug", "--offline"]);
    b.bead(["update", key, "--type", "feature", "--offline"]);
    crate::fixtures::exchange(a, b);
}

#[test]
fn resolve_offline_succeeds_and_rejects_blank_issue_type() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "a");
    let b = Machine::new(&sandbox, "b");
    let key = a.create("Base title");
    let key2 = a.create("Type target");
    a.bead(["sync"]);
    b.bead(["sync"]);

    a.bead(["update", &key, "--title", "From A", "--offline"]);
    b.bead(["update", &key, "--title", "From B", "--offline"]);
    dispute_type(&a, &b, &key2);

    let offline = a.run([
        "resolve",
        &key,
        "--field",
        "title",
        "--value",
        "ok",
        "--offline",
        "--json",
    ]);
    offline.assert_ok();

    let empty_type = a.run([
        "resolve",
        &key2,
        "--field",
        "issue_type",
        "--value",
        "   ",
        "--json",
    ]);
    assert_eq!(code(&empty_type), "VALIDATION");
}

#[test]
fn resolve_publishes_before_checking_still_conflicted() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "a");
    let b = Machine::new(&sandbox, "b");
    let key = a.create("Type race");
    a.bead(["sync"]);
    b.bead(["sync"]);

    dispute_type(&a, &b, &key);

    b.bead(["update", &key, "--type", "chore"]);
    let raced = a.run([
        "resolve",
        &key,
        "--field",
        "issue_type",
        "--value",
        "task",
        "--json",
    ]);
    let body = raced.assert_json();
    assert_eq!(body["still_conflicted"], Json::Bool(true), "{body:?}");
}

#[test]
fn resolve_take_preserves_reopen_reason() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "a");
    let b = Machine::new(&sandbox, "b");
    let key = a.create("Reopen conflict");
    a.bead(["close", &key, "-r", "done once"]);
    a.bead(["sync"]);
    b.bead(["sync"]);

    a.bead(["reopen", &key, "-r", "failed staging", "--offline"]);
    b.bead(["update", &key, "--status", "deferred", "--offline"]);
    crate::fixtures::exchange(&a, &b);

    let conflicts = a.bead(["conflicts"]).unwrap();
    let reopen_entry = conflicts["conflicts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["id"].as_str() == Some(key.as_str()))
        .unwrap();
    let reopen_alt = reopen_entry["fields"]["status"]
        .as_array()
        .unwrap()
        .iter()
        .find(|alt| alt["value"].as_str() == Some("open"))
        .unwrap();
    let taken = a
        .bead([
            "resolve",
            &key,
            "--take",
            reopen_alt["event"].as_str().unwrap(),
        ])
        .unwrap();
    assert_eq!(
        taken["reopen_reason"]["reason"].as_str(),
        Some("failed staging"),
        "{taken:?}"
    );
}

fn competing_set(
    sandbox: &Sandbox,
    title: &str,
    event_id: &str,
    fields: Json,
    [option, value]: [&str; 2],
) -> (Machine, String) {
    let a = machine(sandbox, "a");
    let b = Machine::new(sandbox, "b");
    let key = a.create(title);
    a.bead(["sync"]);
    b.bead(["sync"]);

    let shown = a.show(&key);
    let uid = shown["uid"].as_str().unwrap();
    let event = Event::new(event_id, "set")
        .replica("b1b2c3d4")
        .deps(&[uid])
        .actor(json!({"agent": "codex"}))
        .issue(uid)
        .data(json!({"fields": fields}))
        .json();
    write_segment(&workspace_dir(&b), "b1b2c3d4", &[event]);

    a.bead(["update", &key, option, value, "--offline"]);
    b.bead(["sync"]);
    a.bead(["sync"]);
    (a, key)
}

#[test]
fn custom_status_can_be_adopted_but_not_authored() {
    let sandbox = crate::sandbox();
    let custom_event = "01ff0000-0000-7000-8000-000000000001";
    let (a, key) = competing_set(
        &sandbox,
        "Custom status conflict",
        custom_event,
        json!({"status": "reviewing"}),
        ["--status", "blocked"],
    );
    for status in ["reviewing", "in_progress"] {
        let explicit = a.run(["resolve", &key, "--value", status, "--json"]);
        assert_eq!(code(&explicit), "VALIDATION");
    }
    let taken = a.bead(["resolve", &key, "--take", custom_event]).unwrap();
    assert_eq!(taken["status"].as_str(), Some("reviewing"), "{taken:?}");
}

#[test]
fn resolve_take_normalizes_legacy_boolean_priority() {
    let sandbox = crate::sandbox();
    let bool_event = "01ff0000-0000-7000-8000-000000000021";
    let (a, key) = competing_set(
        &sandbox,
        "Legacy bool priority",
        bool_event,
        json!({"priority": true}),
        ["-p", "3"],
    );
    let resolved = a
        .bead(["resolve", &key, "--field", "priority", "--take", bool_event])
        .unwrap();
    assert_eq!(
        resolved["priority"].as_i64(),
        Some(1),
        "legacy boolean priority true must normalize to integer 1: {resolved:?}"
    );
}

#[test]
fn resolve_human_output_reports_observed_value_after_concurrent_local_update() {
    let sandbox = crate::sandbox();
    let a = rust_machine(&sandbox, "a");
    let b = crate::rust_only(&sandbox, "b");
    let key = a.create("Disputed title");
    b.bead(["sync"]);

    a.bead(["update", &key, "--title", "From A", "--offline"]);
    b.bead(["update", &key, "--title", "From B", "--offline"]);
    crate::fixtures::exchange(&a, &b);

    let gate = Gate::new(&sandbox, "resolve-post-read");
    let failpoint = format!("projection.read@nth(3)={}", gate.action());
    let (resolved, met) = beside(
        || {
            a.cmd(["resolve", &key, "--value", "Settled first"])
                .failpoints(&failpoint)
                .run()
        },
        |finished| {
            gate.meet(finished, || {
                a.bead(["update", &key, "--title", "Later local title", "--offline"]);
            })
        },
    );
    assert!(met.is_some(), "resolve never reached post-lock read gate");
    resolved.assert_ok();
    assert!(
        resolved
            .stdout
            .contains(&format!("✓ Resolved {key} (title = \"Later local title\")")),
        "human resolve output must report observed post-read value: {}",
        resolved.stdout
    );
}

#[test]
fn resolve_same_owner_winning_close_is_not_marked_superseded() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "a");
    let b = Machine::new(&sandbox, "b");
    let key = a.create("Same owner race");
    a.bead(["claim", &key, "--actor", "shared-owner"]);
    b.bead(["sync"]);

    a.bead([
        "update",
        &key,
        "--status",
        "blocked",
        "--offline",
        "--force",
    ]);
    b.bead([
        "update",
        &key,
        "--status",
        "deferred",
        "--offline",
        "--force",
    ]);
    crate::fixtures::exchange(&a, &b);

    publish_losing_close(&a, &b, &key, "shared-owner");

    let resolved = a
        .bead([
            "resolve",
            &key,
            "--value",
            "closed",
            "--actor",
            "shared-owner",
        ])
        .unwrap();
    assert_eq!(resolved["status"].as_str(), Some("closed"), "{resolved:?}");
    assert!(
        resolved.get("superseded").is_none(),
        "winning same-owner close must not report superseded: {resolved:?}"
    );
}

#[test]
fn resolve_human_output_uses_post_sync_key_after_collision() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "a");
    let b = Machine::new(&sandbox, "b");
    let key = a.create("Will collide on key");
    b.bead(["sync"]);
    a.bead(["update", &key, "--title", "Title A", "--offline"]);
    b.bead(["update", &key, "--title", "Title B", "--offline"]);
    crate::fixtures::exchange(&a, &b);

    let key_uid = publish_key_collision(&a, &b, &key);

    let human = a.run(["resolve", &key, "--value", "Settled title"]);
    human.assert_ok();
    let post_key = renumbered_key(&a, &key_uid, &key);
    assert!(
        human.stdout.contains(&format!("✓ Resolved {post_key} ")),
        "human resolve output must use post-sync key {post_key}, not {key}: {}",
        human.stdout
    );
}

#[test]
fn resolve_detects_superseded_after_sibling_worktree_merge_and_unexchanged_push() {
    let sandbox = crate::sandbox();
    let (a, key) = disputed_status(&sandbox, "Shared tracker race", "peer owns it");

    let resolved = during_sibling_sync(&sandbox, &a, &resolve_closed(&key));
    assert_superseded_with_warning(&resolved);
}

fn assert_retry_conflict(title: &str, options: &[&str]) {
    let sandbox = crate::sandbox();
    let a = rust_machine(&sandbox, "a");
    let b = Machine::new(&sandbox, "b");
    let key = a.create(title);
    b.bead(["sync"]).unwrap();

    b.bead(["update", &key, "--status", "blocked", "--offline"])
        .unwrap();

    let mut args = vec!["update", key.as_str()];
    args.extend_from_slice(options);
    let crashed = a
        .cmd(&args)
        .failpoints("ownership.after-publish-ok=exit(99)")
        .run();
    assert_eq!(crashed.returncode(), 99, "{}", crashed.stderr);

    b.bead(["sync"]).unwrap();

    let retried = a.run(&args);
    retried.assert_ok();
    assert!(
        retried
            .stdout
            .contains("status has a concurrent conflict after sync; run `bead conflicts`"),
        "retry of {args:?} must still report status conflict: {}",
        retried.stdout
    );
}

#[test]
fn recognized_update_claim_close_retry_still_reports_status_conflict() {
    assert_retry_conflict(
        "Crash recovery status conflict",
        &["--claim", "--status", "closed"],
    );
}

#[test]
fn recognized_update_in_progress_retry_reports_status_conflict() {
    assert_retry_conflict(
        "Crash recovery in-progress conflict",
        &["--status", "in_progress"],
    );
}
