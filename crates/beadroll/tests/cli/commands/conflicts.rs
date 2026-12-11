use beadroll_test_support::events::Event;
use beadroll_test_support::{Gate, Json, Machine, beside, code, json, parse_json};

use super::fixtures::{create, first_event_id, machine, rust_machine, write_segment};

#[test]
fn resolve_reports_superseded_even_when_push_fails_after_merge() {
    let sandbox = crate::sandbox();
    let a = rust_machine(&sandbox, "a");
    let b = Machine::new(&sandbox, "b");
    let key = create(&a, &["Disputed task"]);
    a.bead(["claim", &key]).unwrap();
    b.bead(["sync"]).unwrap();

    b.bead(["update", &key, "--status", "blocked", "--force"])
        .unwrap();
    a.bead(["update", &key, "--status", "deferred", "--offline"])
        .unwrap();
    let fetch_only = a
        .cmd(["sync", "--json"])
        .failpoints("publish.result@always=error(REMOTE_UNREACHABLE);backoff@always=skip")
        .run();
    assert_eq!(fetch_only.returncode(), 1, "{}", fetch_only.stdout);

    b.bead(["takeover", &key, "-r", "peer took over"]).unwrap();

    let resolved = a
        .cmd([
            "resolve", &key, "--field", "status", "--value", "closed", "--json",
        ])
        .failpoints("publish.result@always=error(REMOTE_UNREACHABLE);backoff@always=skip")
        .run();
    resolved.assert_ok();
    let body = parse_json(&resolved.stdout).unwrap();
    assert!(
        body["superseded"].as_str().is_some(),
        "fetched peer takeover must mark resolve superseded even on push warning: {body:?}"
    );
    assert!(
        body["publish_warning"].as_str().is_some(),
        "push failure warning must still be reported alongside superseded: {body:?}"
    );
}

#[test]
fn resolve_offline_succeeds_and_rejects_blank_issue_type() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "a");
    let b = Machine::new(&sandbox, "b");
    let key = create(&a, &["Base title"]);
    let key2 = create(&a, &["Type target"]);
    a.bead(["sync"]);
    b.bead(["sync"]);

    a.bead(["update", &key, "--title", "From A", "--offline"]);
    b.bead(["update", &key, "--title", "From B", "--offline"]);
    a.bead(["update", &key2, "--type", "bug", "--offline"]);
    b.bead(["update", &key2, "--type", "feature", "--offline"]);
    a.bead(["sync"]);
    b.bead(["sync"]);
    a.bead(["sync"]);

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
    let key = create(&a, &["Type race"]);
    a.bead(["sync"]);
    b.bead(["sync"]);

    a.bead(["update", &key, "--type", "bug", "--offline"]);
    b.bead(["update", &key, "--type", "feature", "--offline"]);
    a.bead(["sync"]);
    b.bead(["sync"]);
    a.bead(["sync"]);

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
    raced.assert_ok();
    let body = parse_json(&raced.stdout).unwrap();
    assert_eq!(body["still_conflicted"], Json::Bool(true), "{body:?}");
}

#[test]
fn resolve_take_preserves_reopen_reason() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "a");
    let b = Machine::new(&sandbox, "b");
    let key = create(&a, &["Reopen conflict"]);
    a.bead(["close", &key, "-r", "done once"]);
    a.bead(["sync"]);
    b.bead(["sync"]);

    a.bead(["reopen", &key, "-r", "failed staging", "--offline"]);
    b.bead(["update", &key, "--status", "deferred", "--offline"]);
    a.bead(["sync"]);
    b.bead(["sync"]);
    a.bead(["sync"]);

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

#[test]
fn resolve_take_adopts_custom_status() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "a");
    let b = Machine::new(&sandbox, "b");
    let key = create(&a, &["Custom status conflict"]);
    a.bead(["sync"]);
    b.bead(["sync"]);

    let uid = a.show(&key)["uid"].as_str().unwrap().to_owned();
    let custom_event = "01ff0000-0000-7000-8000-000000000001";
    let event = Event::new(custom_event, "set")
        .replica("b1b2c3d4")
        .deps(&[&uid])
        .actor(json!({"agent": "codex"}))
        .issue(&uid)
        .data(json!({"fields": {"status": "reviewing"}}))
        .json();
    write_segment(&b, "b1b2c3d4", &[event]);

    a.bead(["update", &key, "--status", "blocked", "--offline"]);
    b.bead(["sync"]);
    a.bead(["sync"]);

    let taken = a.bead(["resolve", &key, "--take", custom_event]).unwrap();
    assert_eq!(taken["status"].as_str(), Some("reviewing"), "{taken:?}");
}

#[test]
fn resolve_take_normalizes_legacy_boolean_priority() {
    let sandbox = crate::sandbox();
    let a = machine(&sandbox, "a");
    let b = Machine::new(&sandbox, "b");
    let key = create(&a, &["Legacy bool priority"]);
    a.bead(["sync"]);
    b.bead(["sync"]);

    let uid = a.show(&key)["uid"].as_str().unwrap().to_owned();
    let bool_event = "01ff0000-0000-7000-8000-000000000021";
    let event = Event::new(bool_event, "set")
        .replica("b1b2c3d4")
        .deps(&[&uid])
        .actor(json!({"agent": "codex"}))
        .issue(&uid)
        .data(json!({"fields": {"priority": true}}))
        .json();
    write_segment(&b, "b1b2c3d4", &[event]);

    a.bead(["update", &key, "-p", "3", "--offline"]);
    b.bead(["sync"]);
    a.bead(["sync"]);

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
    let key = create(&a, &["Disputed title"]);
    b.bead(["sync"]);

    a.bead(["update", &key, "--title", "From A", "--offline"]);
    b.bead(["update", &key, "--title", "From B", "--offline"]);
    a.bead(["sync"]);
    b.bead(["sync"]);
    a.bead(["sync"]);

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
    let key = create(&a, &["Same owner race"]);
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
    a.bead(["sync"]);
    b.bead(["sync"]);
    a.bead(["sync"]);

    let shown = a.show(&key);
    let uid = shown["uid"].as_str().unwrap().to_owned();
    let claim_id = shown["claim"]["id"].as_str().unwrap().to_owned();
    let losing_close = Event::new("01ff0000-0000-7000-8000-000000000009", "close")
        .replica("b1b2c3d4")
        .deps(&[&claim_id])
        .actor(json!({"name": "shared-owner"}))
        .issue(&uid)
        .data(json!({"claim": (claim_id.as_str()), "reason": "peer later"}))
        .json();
    write_segment(&b, "b1b2c3d4", &[losing_close]);
    b.bead(["sync"]);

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
    let key = create(&a, &["Will collide on key"]);
    b.bead(["sync"]);
    a.bead(["update", &key, "--title", "Title A", "--offline"]);
    b.bead(["update", &key, "--title", "Title B", "--offline"]);
    a.bead(["sync"]);
    b.bead(["sync"]);
    a.bead(["sync"]);

    let a_machine = a.bead(["info"]).unwrap()["machine"]
        .as_str()
        .unwrap()
        .to_owned();
    let init_id = first_event_id(&b, &a_machine);
    let key_uid = a.show(&key)["uid"].as_str().unwrap().to_owned();
    let earlier_uid = "01900000-0000-7000-8000-000000000099";
    let earlier_create = Event::new(earlier_uid, "create")
        .replica("c1c2c3d4")
        .deps(&[&init_id])
        .actor(json!({"agent": "codex"}))
        .issue(earlier_uid)
        .data(json!({
            "key": (key.as_str()),
            "fields": {"title": "Earlier owner of key", "issue_type": "task", "priority": 2, "status": "open"}
        }))
        .json();
    write_segment(&b, "c1c2c3d4", &[earlier_create]);
    b.bead(["sync"]);

    let human = a.run(["resolve", &key, "--value", "Settled title"]);
    human.assert_ok();
    let post_key = a.bead(["show", &key_uid, "--by-uid"]).unwrap()[0]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_ne!(post_key, key, "key collision must rename resolved issue");
    assert!(
        human.stdout.contains(&format!("✓ Resolved {post_key} ")),
        "human resolve output must use post-sync key {post_key}, not {key}: {}",
        human.stdout
    );
}

#[test]
fn resolve_detects_superseded_after_sibling_worktree_merge_and_unexchanged_push() {
    let sandbox = crate::sandbox();
    let a = rust_machine(&sandbox, "a");
    let b = Machine::new(&sandbox, "b");
    let key = create(&a, &["Shared tracker race"]);
    a.bead(["claim", &key]).unwrap();
    b.bead(["sync"]).unwrap();

    b.bead(["update", &key, "--status", "blocked", "--force"])
        .unwrap();
    a.bead(["update", &key, "--status", "deferred", "--offline"])
        .unwrap();
    let fetch_only = a
        .cmd(["sync", "--json"])
        .failpoints("publish.result@always=error(REMOTE_UNREACHABLE);backoff@always=skip")
        .run();
    assert_eq!(fetch_only.returncode(), 1, "{}", fetch_only.stdout);
    b.bead(["takeover", &key, "-r", "peer owns it"]).unwrap();

    let gate = Gate::new(&sandbox, "resolve-sibling-merge");
    let failpoint = format!(
        "fetch.fetched@nth(1)={};publish.result@always=error(REMOTE_UNREACHABLE);backoff@always=skip",
        gate.action()
    );
    let (resolved, met) = beside(
        || {
            a.cmd([
                "resolve", &key, "--field", "status", "--value", "closed", "--json",
            ])
            .failpoints(&failpoint)
            .run()
        },
        |finished| {
            gate.meet(finished, || {
                let pulled = a
                    .cmd(["sync", "--json"])
                    .failpoints(
                        "publish.result@always=error(REMOTE_UNREACHABLE);backoff@always=skip",
                    )
                    .run();
                assert_eq!(pulled.returncode(), 1, "{}", pulled.stdout);
            })
        },
    );
    assert!(met.is_some(), "resolve never reached fetch.fetched gate");
    resolved.assert_ok();
    let body = parse_json(&resolved.stdout).unwrap();
    assert!(
        body["superseded"].as_str().is_some(),
        "sibling worktree merge of takeover must mark resolve superseded even on unexchanged push failure: {body:?}"
    );
    assert!(
        body["publish_warning"].as_str().is_some(),
        "push failure warning must still accompany superseded: {body:?}"
    );
}

#[test]
fn recognized_update_claim_close_retry_still_reports_status_conflict() {
    let sandbox = crate::sandbox();
    let a = rust_machine(&sandbox, "a");
    let b = Machine::new(&sandbox, "b");
    let key = create(&a, &["Crash recovery status conflict"]);
    b.bead(["sync"]).unwrap();

    b.bead(["update", &key, "--status", "blocked", "--offline"])
        .unwrap();

    let crashed = a
        .cmd(["update", &key, "--claim", "--status", "closed"])
        .failpoints("ownership.after-publish-ok=exit(99)")
        .run();
    assert_eq!(crashed.returncode(), 99, "{}", crashed.stderr);

    b.bead(["sync"]).unwrap();

    let retried = a.run(["update", &key, "--claim", "--status", "closed"]);
    retried.assert_ok();
    assert!(
        retried
            .stdout
            .contains("status has a concurrent conflict after sync; run `bead conflicts`"),
        "recognized crash-recovery retry must still report status conflict: {}",
        retried.stdout
    );
}

#[test]
fn recognized_update_in_progress_retry_reports_status_conflict() {
    let sandbox = crate::sandbox();
    let a = rust_machine(&sandbox, "a");
    let b = Machine::new(&sandbox, "b");
    let key = create(&a, &["Crash recovery in-progress conflict"]);
    b.bead(["sync"]).unwrap();

    b.bead(["update", &key, "--status", "blocked", "--offline"])
        .unwrap();

    let crashed = a
        .cmd(["update", &key, "--status", "in_progress"])
        .failpoints("ownership.after-publish-ok=exit(99)")
        .run();
    assert_eq!(crashed.returncode(), 99, "{}", crashed.stderr);

    b.bead(["sync"]).unwrap();

    let retried = a.run(["update", &key, "--status", "in_progress"]);
    retried.assert_ok();
    assert!(
        retried
            .stdout
            .contains("status has a concurrent conflict after sync; run `bead conflicts`"),
        "recognized in_progress retry must report concurrent status conflict: {}",
        retried.stdout
    );
}
