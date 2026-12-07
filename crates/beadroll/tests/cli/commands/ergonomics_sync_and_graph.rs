use std::path::PathBuf;
use std::process::Command;

use beadroll_test_support::{Json, Machine, Sandbox, code, git, json_id, json_ids, parse_json};

fn init_machine(sandbox: &Sandbox, name: &str) -> Machine {
    let m = Machine::new(sandbox, name);
    m.bead(["init", "--prefix", "ex"]);
    m
}

fn create(m: &Machine, args: &[&str]) -> String {
    let mut full = vec!["create"];
    full.extend_from_slice(args);
    json_id(&m.bead(full).expect("create succeeds"))
}

fn progress_of(node: &Json) -> Option<(i64, i64)> {
    Some((
        node.get("children_done")?.as_i64()?,
        node.get("children_total")?.as_i64()?,
    ))
}

#[test]
fn unclaimed_online_close_publishes_before_reporting_unblocked() {
    let sandbox = crate::sandbox();
    let a = init_machine(&sandbox, "a");
    let b = Machine::new(&sandbox, "b");
    let blocker = create(&a, &["Unclaimed blocker"]);
    let waiter = create(&a, &["Waiting task"]);
    a.bead(["dep", "add", &waiter, &blocker]);
    b.bead(["sync"]);

    let second_blocker = create(&b, &["Remote second blocker"]);
    b.bead(["dep", "add", &waiter, &second_blocker]);

    let closed = a.bead(["close", &blocker, "-r", "done"]).unwrap();
    let unblocked = closed[0].get("unblocked").and_then(Json::as_array);
    assert!(
        unblocked.is_none_or(|list| list.is_empty()),
        "online unclaimed close must publish and merge remote blocker before reporting unblocked: {closed:?}"
    );

    b.bead(["sync"]);
    assert_eq!(b.show(&blocker)["status"].as_str(), Some("closed"));
}

#[test]
fn batch_close_attributes_feedback_to_closing_items_not_unchanged_siblings() {
    let sandbox = crate::sandbox();
    let a = init_machine(&sandbox, "a");

    let epic1 = create(&a, &["Epic one", "--type", "epic"]);
    let b1 = create(&a, &["Blocker one", "--parent", &epic1]);
    let w1 = create(&a, &["Waiter one"]);
    a.bead(["dep", "add", &w1, &b1]);

    let already = create(&a, &["Already done"]);
    a.bead(["close", &already, "-r", "earlier"]);

    let single_active = a.bead(["close", &b1, &already, "-r", "batch"]).unwrap();
    let rows = single_active.as_array().unwrap();
    assert_eq!(rows.len(), 2);
    let r0_unblocked = json_ids(&rows[0]["unblocked"]);
    assert!(
        r0_unblocked.contains(&w1),
        "closing item must receive unblocked feedback: {rows:?}"
    );
    assert_eq!(
        rows[0]["epic_progress"][0]["id"].as_str(),
        Some(epic1.as_str()),
        "closing item must receive epic progress: {rows:?}"
    );
    assert!(
        rows[1].get("unblocked").is_none(),
        "unchanged sibling must not claim unblocked feedback: {rows:?}"
    );
    assert!(
        rows[1].get("epic_progress").is_none(),
        "unchanged sibling must not claim epic progress: {rows:?}"
    );

    let epic_a = create(&a, &["Epic A", "--type", "epic"]);
    let task_a = create(&a, &["Task A", "--parent", &epic_a]);
    let wait_a = create(&a, &["Wait A"]);
    a.bead(["dep", "add", &wait_a, &task_a]);

    let epic_b = create(&a, &["Epic B", "--type", "epic"]);
    let task_b = create(&a, &["Task B", "--parent", &epic_b]);
    let wait_b = create(&a, &["Wait B"]);
    a.bead(["dep", "add", &wait_b, &task_b]);

    let both = a.bead(["close", &task_a, &task_b, "-r", "pair"]).unwrap();
    let pair = both.as_array().unwrap();
    let p0_unblocked = json_ids(&pair[0]["unblocked"]);
    let p1_unblocked = json_ids(&pair[1]["unblocked"]);
    assert!(p0_unblocked.contains(&wait_a) && !p0_unblocked.contains(&wait_b));
    assert_eq!(
        pair[0]["epic_progress"][0]["id"].as_str(),
        Some(epic_a.as_str())
    );
    assert!(p1_unblocked.contains(&wait_b) && !p1_unblocked.contains(&wait_a));
    assert_eq!(
        pair[1]["epic_progress"][0]["id"].as_str(),
        Some(epic_b.as_str())
    );

    let dup_blocker = create(&a, &["Dup blocker"]);
    let dup_waiter = create(&a, &["Dup waiter"]);
    a.bead(["dep", "add", &dup_waiter, &dup_blocker]);
    let dup = a.bead(["close", &dup_blocker, &dup_blocker]).unwrap();
    let dup_rows = dup.as_array().unwrap();
    assert_eq!(
        dup_rows[0]["unblocked"][0]["id"].as_str(),
        Some(dup_waiter.as_str())
    );
    assert!(dup_rows[1].get("unblocked").is_none(), "{dup_rows:?}");
}

#[test]
fn resolve_uses_own_event_for_superseded_and_reports_post_sync_key() {
    let sandbox = crate::sandbox();
    let a = init_machine(&sandbox, "a");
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

    let info_b = b.bead(["info"]).unwrap();
    let ws_b = PathBuf::from(info_b["path"].as_str().unwrap());
    let synth_dir = ws_b.join("events").join("b1b2c3d4");
    std::fs::create_dir_all(&synth_dir).unwrap();
    let losing_close = format!(
        r#"{{"v":1,"id":"01ff0000-0000-7000-8000-000000000009","replica":"b1b2c3d4","deps":["{claim_id}"],"actor":{{"name":"shared-owner"}},"op":"close","issue":"{uid}","data":{{"claim":"{claim_id}","reason":"peer later"}}}}"#
    );
    std::fs::write(synth_dir.join("000001.jsonl"), format!("{losing_close}\n")).unwrap();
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

    let key2 = create(&a, &["Will collide on key"]);
    b.bead(["sync"]);
    a.bead(["update", &key2, "--title", "Title A", "--offline"]);
    b.bead(["update", &key2, "--title", "Title B", "--offline"]);
    a.bead(["sync"]);
    b.bead(["sync"]);
    a.bead(["sync"]);

    let a_machine = a.bead(["info"]).unwrap()["machine"]
        .as_str()
        .unwrap()
        .to_owned();
    let first_line =
        std::fs::read_to_string(ws_b.join("events").join(&a_machine).join("000001.jsonl")).unwrap();
    let init_id = parse_json(first_line.lines().next().unwrap()).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let key2_uid = a.show(&key2)["uid"].as_str().unwrap().to_owned();
    let earlier_uid = "01900000-0000-7000-8000-000000000099";
    let collide_dir = ws_b.join("events").join("c1c2c3d4");
    std::fs::create_dir_all(&collide_dir).unwrap();
    let earlier_create = format!(
        r#"{{"v":1,"id":"{earlier_uid}","replica":"c1c2c3d4","deps":["{init_id}"],"actor":{{"agent":"codex"}},"op":"create","issue":"{earlier_uid}","data":{{"key":"{key2}","fields":{{"title":"Earlier owner of key","issue_type":"task","priority":2,"status":"open"}}}}}}"#
    );
    std::fs::write(
        collide_dir.join("000001.jsonl"),
        format!("{earlier_create}\n"),
    )
    .unwrap();
    b.bead(["sync"]);

    let human = a.run(["resolve", &key2, "--value", "Settled title"]);
    assert_eq!(human.returncode(), 0, "{}", human.stderr);
    let post_key = a.bead(["show", &key2_uid, "--by-uid"]).unwrap()[0]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_ne!(post_key, key2, "key collision must rename resolved issue");
    assert!(
        human.stdout.contains(&format!("✓ Resolved {post_key} ")),
        "human resolve output must use post-sync key {post_key}, not {key2}: {}",
        human.stdout
    );
}

#[test]
fn context_handles_closed_epic_ancestor_detached_head_and_unborn_branch() {
    let sandbox = crate::sandbox();
    let a = init_machine(&sandbox, "a");

    let epic = create(&a, &["Done epic", "--type", "epic"]);
    let task = create(&a, &["Done task", "--parent", &epic]);
    a.bead(["close", &task]);
    a.bead(["close", &epic]);

    let ctx = a.bead(["context", &task]).unwrap();
    let ancestor = &ctx["ancestors"][0];
    assert_eq!(ancestor["id"].as_str(), Some(epic.as_str()));
    assert_eq!(
        ancestor["progress"]["ready_to_close"],
        Json::Bool(false),
        "closed epic ancestor must not be marked ready_to_close: {ctx:?}"
    );

    git(["checkout", "--detach", "HEAD"], Some(a.checkout()));
    let detached = create(&a, &["Recorded on detached HEAD"]);
    let detached_ctx = a.bead(["context", &detached]).unwrap();
    let commits = detached_ctx["git"]["recent_commits"].as_array().unwrap();
    assert!(
        !commits.is_empty(),
        "detached HEAD issue must still expose recent_commits: {detached_ctx:?}"
    );

    let unborn_dir = sandbox.root().join("unborn-repo");
    std::fs::create_dir_all(&unborn_dir).unwrap();
    git(["init", "-b", "feat/unborn"], Some(&unborn_dir));
    let unborn_home = sandbox.root().join("unborn-home");
    let init_out = Command::new(sandbox.bead())
        .args(["init", "--prefix", "ub", "--json"])
        .current_dir(&unborn_dir)
        .env("BEAD_HOME", &unborn_home)
        .output()
        .unwrap();
    assert!(
        init_out.status.success(),
        "{}",
        String::from_utf8_lossy(&init_out.stderr)
    );
    let prime_out = Command::new(sandbox.bead())
        .args(["prime", "--json"])
        .current_dir(&unborn_dir)
        .env("BEAD_HOME", &unborn_home)
        .output()
        .unwrap();
    assert!(
        prime_out.status.success(),
        "{}",
        String::from_utf8_lossy(&prime_out.stderr)
    );
    let prime = parse_json(&String::from_utf8_lossy(&prime_out.stdout)).unwrap();
    assert_eq!(
        prime["current_branch"].as_str(),
        Some("feat/unborn"),
        "unborn git branch must be reported before first commit: {prime:?}"
    );
}

#[test]
fn schema_resolve_marks_take_and_value_exclusive_and_cli_rejects_both() {
    let sandbox = crate::sandbox();
    let a = init_machine(&sandbox, "a");
    let key = create(&a, &["Any issue"]);

    let schema = a.bead(["schema", "resolve"]).unwrap();
    let options = schema["commands"][0]["args"].as_array().unwrap();
    for flag in ["--take", "--value"] {
        let entry = options
            .iter()
            .find(|opt| {
                opt["flags"]
                    .as_array()
                    .is_some_and(|flags| flags.iter().any(|f| f.as_str() == Some(flag)))
            })
            .unwrap_or_else(|| panic!("missing {flag} in resolve schema: {schema:?}"));
        assert_eq!(
            entry["exclusive"],
            Json::Bool(true),
            "{flag} must be marked exclusive: {entry:?}"
        );
    }

    let both = a.run(["resolve", &key, "--take", "abc", "--value", "def", "--json"]);
    assert_eq!(both.returncode(), 2, "{}", both.stderr);
    assert_eq!(code(&both), "USAGE");
}

#[test]
fn diff_and_prime_sync_preserve_fallback_details_and_propagate_fatal_errors() {
    let sandbox = crate::sandbox();
    let a = init_machine(&sandbox, "a");
    create(&a, &["Local issue"]);

    let unreachable = a
        .cmd(["diff", "--sync", "--json"])
        .env(
            "BEAD_FAILPOINTS",
            "fetch.result@always=error(REMOTE_UNREACHABLE);backoff@always=skip",
        )
        .run();
    assert_eq!(unreachable.returncode(), 0, "{}", unreachable.stderr);
    let diff_body = parse_json(&unreachable.stdout).unwrap();
    let note = diff_body["sync_note"].as_str().unwrap();
    assert!(
        note.contains("REMOTE_UNREACHABLE") && note.contains("fetch.result"),
        "fallback sync_note must retain error details: {note}"
    );

    let prime_unreachable = a
        .cmd(["prime", "--sync", "--json"])
        .env(
            "BEAD_FAILPOINTS",
            "fetch.result@always=error(REMOTE_UNREACHABLE);backoff@always=skip",
        )
        .run();
    assert_eq!(
        prime_unreachable.returncode(),
        0,
        "{}",
        prime_unreachable.stderr
    );
    let prime_body = parse_json(&prime_unreachable.stdout).unwrap();
    let prime_note = prime_body["sync_note"].as_str().unwrap();
    assert!(
        prime_note.contains("REMOTE_UNREACHABLE") && prime_note.contains("fetch.result"),
        "prime fallback sync_note must retain error details: {prime_note}"
    );

    let fatal_diff = a
        .cmd(["diff", "--sync", "--json"])
        .env(
            "BEAD_FAILPOINTS",
            "fetch.result@always=error(FORMAT_UNSUPPORTED)",
        )
        .run();
    assert_eq!(fatal_diff.returncode(), 1, "{}", fatal_diff.stdout);
    assert_eq!(code(&fatal_diff), "FORMAT_UNSUPPORTED");

    let fatal_prime = a
        .cmd(["prime", "--sync", "--json"])
        .env(
            "BEAD_FAILPOINTS",
            "fetch.result@always=error(FORMAT_UNSUPPORTED)",
        )
        .run();
    assert_eq!(fatal_prime.returncode(), 1, "{}", fatal_prime.stdout);
    assert_eq!(code(&fatal_prime), "FORMAT_UNSUPPORTED");
}

#[test]
fn tree_diamond_chain_progress_and_single_snapshot_verbose_log_are_exact() {
    let sandbox = crate::sandbox();
    let a = init_machine(&sandbox, "a");

    let c0 = create(&a, &["Chain 0", "--type", "epic"]);
    let c1 = create(&a, &["Chain 1", "--parent", &c0]);
    let c2 = create(&a, &["Chain 2", "--parent", &c1]);
    let d_top = create(&a, &["Diamond top", "--parent", &c2]);
    let d_left = create(&a, &["Diamond left", "--parent", &d_top]);
    let d_right = create(&a, &["Diamond right", "--parent", &d_top]);
    let d_bot = create(&a, &["Diamond bottom", "--parent", &d_left]);
    a.bead(["dep", "add", &d_bot, &d_right, "--type", "parent-child"]);

    a.bead(["close", &c1]);
    a.bead(["close", &d_left]);
    a.bead(["close", &d_bot]);

    let tree = a.bead(["tree", &c0, "--all"]).unwrap();
    let nodes = tree["nodes"].as_array().unwrap();
    for (key, expected) in [
        (c0.as_str(), (3, 6)),
        (c1.as_str(), (2, 5)),
        (c2.as_str(), (2, 4)),
        (d_top.as_str(), (2, 3)),
        (d_left.as_str(), (1, 1)),
        (d_right.as_str(), (1, 1)),
    ] {
        let node = nodes
            .iter()
            .find(|n| n["id"].as_str() == Some(key))
            .unwrap_or_else(|| panic!("missing {key} in {nodes:?}"));
        assert_eq!(
            progress_of(node),
            Some(expected),
            "wrong progress for {key}: {node:?}"
        );
    }

    let cursor = a.bead(["prime"]).unwrap()["cursor"]
        .as_str()
        .unwrap()
        .to_owned();
    a.bead(["comments", "add", &c0, "after cursor"]);
    let verbose = a.bead(["log", "-v", "--since", &cursor]).unwrap();
    let entries = verbose.as_array().unwrap();
    assert_eq!(entries.len(), 1, "{entries:?}");
    assert!(
        entries[0]["summary"]
            .as_str()
            .is_some_and(|s| s.contains("after cursor")),
        "{entries:?}"
    );
    assert!(
        entries[0].get("commit").is_some(),
        "verbose log must always include commit key: {entries:?}"
    );
}
