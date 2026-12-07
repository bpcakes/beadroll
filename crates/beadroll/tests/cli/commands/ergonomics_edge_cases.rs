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

#[test]
fn schema_exports_boolean_and_int_types_and_runs_without_writable_tmp() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("schema-ro");
    std::fs::create_dir(&root).unwrap();
    let missing_tmp = root.join("no-such-tmp");

    let out = Command::new(sandbox.bead())
        .args(["schema", "list", "--json"])
        .current_dir(&root)
        .env("TMPDIR", &missing_tmp)
        .env("BEAD_HOME", root.join("state"))
        .output()
        .expect("schema runs without writable tmp");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let doc = parse_json(&String::from_utf8(out.stdout).unwrap()).unwrap();
    let args = doc["commands"][0]["args"].as_array().unwrap();
    let all_flag = args
        .iter()
        .find(|a| a["name"].as_str() == Some("all"))
        .unwrap();
    assert_eq!(all_flag["type"].as_str(), Some("boolean"));
    assert_eq!(all_flag["default"], Json::Bool(false));

    let limit_arg = args
        .iter()
        .find(|a| a["name"].as_str() == Some("limit"))
        .unwrap();
    assert_eq!(limit_arg["type"].as_str(), Some("integer"));
    assert_eq!(limit_arg["default"].as_i64(), Some(50));

    let io_entry = doc["error_codes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["code"].as_str() == Some("IO"))
        .unwrap();
    assert!(
        !io_entry["description"]
            .as_str()
            .unwrap()
            .contains("nothing was left half-done"),
        "{io_entry:?}"
    );
}

#[test]
fn diff_and_prime_sync_read_adopted_workspace_after_remote_move_and_reject_negative_limit() {
    let sandbox = crate::sandbox();
    let a = init_machine(&sandbox, "a");
    let item = create(&a, &["Published before move"]);
    a.bead(["sync"]);

    let moved = sandbox.root().join("moved.git");
    git(
        [
            "clone",
            "--mirror",
            sandbox.origin().to_str().unwrap(),
            moved.to_str().unwrap(),
        ],
        None,
    );

    let b = Machine::new(&sandbox, "b");
    git(
        ["remote", "set-url", "origin", moved.to_str().unwrap()],
        Some(b.checkout()),
    );
    let bad_limit = b.run(["diff", "--sync", "--limit", "-1", "--json"]);
    assert_eq!(code(&bad_limit), "VALIDATION");
    assert!(!b.home().join("moved.json").exists());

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

    let c = Machine::new(&sandbox, "c");
    git(
        ["remote", "set-url", "origin", moved.to_str().unwrap()],
        Some(c.checkout()),
    );
    let primed = c.bead(["prime", "--sync"]).unwrap();
    assert_eq!(primed["prefix"].as_str(), Some("ex"), "{primed:?}");
    assert_eq!(primed["ready_count"].as_i64(), Some(1), "{primed:?}");
}

#[test]
fn context_includes_inherited_parent_blockers_and_log_by_excludes_null_fields() {
    let sandbox = crate::sandbox();
    let a = init_machine(&sandbox, "a");
    let gate = create(&a, &["External prerequisite"]);
    let epic = create(&a, &["Blocked epic", "-t", "epic"]);
    let child = create(&a, &["Blocked child", "--parent", &epic]);
    a.bead(["dep", "add", &epic, &gate]);

    let bundle = a.bead(["context", &child]).unwrap();
    assert_eq!(bundle["issue"]["blocked"], Json::Bool(true));
    assert_eq!(json_ids(&bundle["predecessors"]), [gate.as_str()]);

    let by_none = a.bead(["log", "--by", "none"]).unwrap();
    assert!(
        by_none.as_array().unwrap().is_empty(),
        "null actor fields must not match 'none': {by_none:?}"
    );
}

#[test]
fn tree_reexpands_shared_node_when_later_reached_at_shallower_depth() {
    let sandbox = crate::sandbox();
    let a = init_machine(&sandbox, "a");
    let root = create(&a, &["Root", "-t", "epic", "-p", "1"]);
    let branch = create(&a, &["Branch A", "--parent", &root, "-p", "1"]);
    let shared = create(&a, &["Shared X", "--parent", &branch, "-p", "2"]);
    let mid = create(&a, &["Mid Y", "--parent", &shared, "-p", "2"]);
    let deep = create(&a, &["Deep Z", "--parent", &mid, "-p", "2"]);
    a.bead(["dep", "add", &shared, &root, "--type", "parent-child"]);

    let capped = a.bead(["tree", &root, "--depth", "3"]).unwrap();
    let ids = json_ids(&capped["nodes"]);
    assert!(
        ids.contains(&deep),
        "Z is depth 3 via root->X->Y->Z and must appear: {ids:?}"
    );
}

#[test]
fn resolve_publishes_before_checking_conflict_preserves_reopen_reason_and_validates_types() {
    let sandbox = crate::sandbox();
    let a = init_machine(&sandbox, "a");
    let b = Machine::new(&sandbox, "b");
    let key = create(&a, &["Base title"]);
    let reopened_key = create(&a, &["Reopen conflict"]);
    a.bead(["close", &reopened_key, "-r", "done once"]);
    a.bead(["sync"]);
    b.bead(["sync"]);

    a.bead(["update", &key, "--title", "From A", "--offline"]);
    b.bead(["update", &key, "--title", "From B", "--offline"]);
    a.bead(["sync"]);
    b.bead(["sync"]);
    a.bead(["sync"]);

    let blank_type = a.run([
        "resolve",
        &key,
        "--field",
        "title",
        "--value",
        "ok",
        "--offline",
        "--json",
    ]);
    assert_eq!(blank_type.returncode(), 0, "{}", blank_type.stderr);

    let key2 = create(&a, &["Type target"]);
    a.bead(["sync"]);
    b.bead(["sync"]);
    a.bead(["update", &key2, "--type", "bug", "--offline"]);
    b.bead(["update", &key2, "--type", "feature", "--offline"]);
    a.bead(["sync"]);
    b.bead(["sync"]);
    a.bead(["sync"]);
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

    b.bead(["update", &key2, "--type", "chore"]);
    let raced = a.run([
        "resolve",
        &key2,
        "--field",
        "issue_type",
        "--value",
        "task",
        "--json",
    ]);
    assert_eq!(raced.returncode(), 0, "{}", raced.stderr);
    let body = parse_json(&raced.stdout).unwrap();
    assert_eq!(body["still_conflicted"], Json::Bool(true), "{body:?}");

    a.bead(["reopen", &reopened_key, "-r", "failed staging", "--offline"]);
    b.bead(["update", &reopened_key, "--status", "deferred", "--offline"]);
    a.bead(["sync"]);
    b.bead(["sync"]);
    a.bead(["sync"]);
    let conflicts = a.bead(["conflicts"]).unwrap();
    let reopen_entry = conflicts["conflicts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["id"].as_str() == Some(reopened_key.as_str()))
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
            &reopened_key,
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
fn resolve_allows_adopting_custom_status_and_stats_tolerates_unpublished_error() {
    let sandbox = crate::sandbox();
    let a = init_machine(&sandbox, "a");
    let b = Machine::new(&sandbox, "b");
    let key = create(&a, &["Custom status conflict"]);
    a.bead(["sync"]);
    b.bead(["sync"]);

    let uid = a.show(&key)["uid"].as_str().unwrap().to_owned();
    let info_b = b.bead(["info"]).unwrap();
    let replica_b = "b1b2c3d4";
    let ws_b = std::path::PathBuf::from(info_b["path"].as_str().unwrap());
    let seg_dir = ws_b.join("events").join(replica_b);
    std::fs::create_dir_all(&seg_dir).unwrap();
    let seg_path = seg_dir.join("000001.jsonl");
    let custom_event = "01ff0000-0000-7000-8000-000000000001";
    let line = format!(
        r#"{{"v":1,"id":"{custom_event}","replica":"{replica_b}","deps":["{uid}"],"actor":{{"agent":"codex"}},"op":"set","issue":"{uid}","data":{{"fields":{{"status":"reviewing"}}}}}}"#,
    );
    std::fs::write(&seg_path, format!("{line}\n")).unwrap();

    a.bead(["update", &key, "--status", "blocked", "--offline"]);
    b.bead(["sync"]);
    a.bead(["sync"]);

    let taken = a.bead(["resolve", &key, "--take", custom_event]).unwrap();
    assert_eq!(taken["status"].as_str(), Some("reviewing"), "{taken:?}");

    let info_a = a.bead(["info"]).unwrap();
    let ws_a = std::path::PathBuf::from(info_a["path"].as_str().unwrap());
    let meta_path = ws_a.join("meta.json");
    let raw_meta = std::fs::read_to_string(&meta_path).unwrap();
    let mut meta = parse_json(&raw_meta).unwrap();
    if let Json::Object(ref mut map) = meta
        && let Some(Json::Object(entries)) = map.get_mut("published")
    {
        for value in entries.values_mut() {
            *value = Json::from("not-a-number");
        }
    }
    let broken = beadroll_core::json::write(&meta, beadroll_core::json::Format::INDENTED).unwrap();
    std::fs::write(&meta_path, broken).unwrap();

    let stats = a.bead(["stats"]).unwrap();
    assert_eq!(stats["unpublished"], Json::Null, "{stats:?}");
    assert!(
        stats["unpublished_error"].as_str().is_some(),
        "stats must return unpublished_error instead of failing: {stats:?}"
    );
}

#[test]
fn close_feedback_excludes_unrelated_remote_work_and_drops_claimed_waiters() {
    let sandbox = crate::sandbox();
    let a = init_machine(&sandbox, "a");
    let b = Machine::new(&sandbox, "b");
    let blocker = create(&a, &["Claimed blocker"]);
    let waiter = create(&a, &["Waiter"]);
    a.bead(["dep", "add", &waiter, &blocker]);
    a.bead(["claim", &blocker]);
    b.bead(["sync"]);

    let unrelated = create(&b, &["Unrelated remote task"]);
    b.bead(["claim", &waiter]);

    let closed = a.bead(["close", &blocker, "-r", "done"]).unwrap();
    let unblocked = closed[0].get("unblocked").and_then(Json::as_array);
    assert!(
        unblocked.is_none_or(|list| list.is_empty()),
        "claimed waiter and unrelated remote task must not appear in unblocked: {closed:?}"
    );
    let _ = unrelated;
}
