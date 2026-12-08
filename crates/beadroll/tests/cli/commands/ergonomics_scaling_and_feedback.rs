use std::path::PathBuf;

use beadroll_test_support::{
    Gate, Json, Machine, Sandbox, beside, code, git, json_id, json_ids, parse_json,
};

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
fn diff_and_prime_sync_keep_adopted_workspace_when_retry_exchange_fails() {
    let sandbox = crate::sandbox();
    let a = init_machine(&sandbox, "a");
    let item = create(&a, &["Published before move"]);
    a.bead(["sync"]);

    let moved = sandbox.root().join("moved-retry.git");
    git(
        [
            "clone",
            "--mirror",
            sandbox.origin().to_str().unwrap(),
            moved.to_str().unwrap(),
        ],
        None,
    );

    let b = crate::rust_only(&sandbox, "b");
    b.bead(["sync"]);
    git(
        ["remote", "set-url", "origin", moved.to_str().unwrap()],
        Some(b.checkout()),
    );
    let diff_fallback = b
        .cmd(["diff", "--sync", "--json"])
        .env(
            "BEAD_FAILPOINTS",
            "fetch.result@nth(2)=error(REMOTE_UNREACHABLE);backoff@always=skip",
        )
        .run();
    assert_eq!(diff_fallback.returncode(), 0, "{}", diff_fallback.stderr);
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

    let c = crate::rust_only(&sandbox, "c");
    c.bead(["sync"]);
    git(
        ["remote", "set-url", "origin", moved.to_str().unwrap()],
        Some(c.checkout()),
    );
    let prime_fallback = c
        .cmd(["prime", "--sync", "--json"])
        .env(
            "BEAD_FAILPOINTS",
            "fetch.result@nth(2)=error(REMOTE_UNREACHABLE);backoff@always=skip",
        )
        .run();
    assert_eq!(prime_fallback.returncode(), 0, "{}", prime_fallback.stderr);
    let prime_body = parse_json(&prime_fallback.stdout).unwrap();
    assert_eq!(prime_body["prefix"].as_str(), Some("ex"), "{prime_body:?}");
    assert_eq!(
        prime_body["ready_count"].as_i64(),
        Some(1),
        "{prime_body:?}"
    );
}

#[test]
fn unclaimed_close_refreshes_post_sync_key_and_same_owner_winning_close_keeps_feedback() {
    let sandbox = crate::sandbox();
    let a = init_machine(&sandbox, "a");
    let b = Machine::new(&sandbox, "b");

    let blocker = create(&a, &["Unclaimed key collision"]);
    let waiter = create(&a, &["Waiter for unclaimed"]);
    a.bead(["dep", "add", &waiter, &blocker]);
    b.bead(["sync"]);

    let blocker_uid = a.show(&blocker)["uid"].as_str().unwrap().to_owned();
    let a_machine = a.bead(["info"]).unwrap()["machine"]
        .as_str()
        .unwrap()
        .to_owned();
    let info_b = b.bead(["info"]).unwrap();
    let ws_b = PathBuf::from(info_b["path"].as_str().unwrap());
    let first_line =
        std::fs::read_to_string(ws_b.join("events").join(&a_machine).join("000001.jsonl")).unwrap();
    let init_id = parse_json(first_line.lines().next().unwrap()).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let earlier_uid = "01900000-0000-7000-8000-000000000088";
    let collide_dir = ws_b.join("events").join("c1c2c3d4");
    std::fs::create_dir_all(&collide_dir).unwrap();
    let earlier_create = format!(
        r#"{{"v":1,"id":"{earlier_uid}","replica":"c1c2c3d4","deps":["{init_id}"],"actor":{{"agent":"codex"}},"op":"create","issue":"{earlier_uid}","data":{{"key":"{blocker}","fields":{{"title":"Earlier owner","issue_type":"task","priority":2,"status":"open"}}}}}}"#
    );
    std::fs::write(
        collide_dir.join("000001.jsonl"),
        format!("{earlier_create}\n"),
    )
    .unwrap();
    b.bead(["sync"]);

    let human_close = a.run(["close", &blocker, "-r", "done"]);
    assert_eq!(human_close.returncode(), 0, "{}", human_close.stderr);
    let post_key = a.bead(["show", &blocker_uid, "--by-uid"]).unwrap()[0]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_ne!(post_key, blocker, "collision must renumber blocker");
    assert!(
        human_close.stdout.contains(&format!("Closed {post_key}:")),
        "unclaimed close must report post-sync key {post_key}, not {blocker}: {}",
        human_close.stdout
    );

    let claimed_blocker = create(&a, &["Claimed race blocker"]);
    let claimed_waiter = create(&a, &["Waiter for claimed"]);
    a.bead(["dep", "add", &claimed_waiter, &claimed_blocker]);
    a.bead(["claim", &claimed_blocker, "--actor", "same-owner"]);
    b.bead(["sync"]);

    let shown = a.show(&claimed_blocker);
    let uid = shown["uid"].as_str().unwrap().to_owned();
    let claim_id = shown["claim"]["id"].as_str().unwrap().to_owned();
    let race_dir = ws_b.join("events").join("d1d2d3d4");
    std::fs::create_dir_all(&race_dir).unwrap();
    let losing_close = format!(
        r#"{{"v":1,"id":"01ff0000-0000-7000-8000-000000000019","replica":"d1d2d3d4","deps":["{claim_id}"],"actor":{{"name":"same-owner"}},"op":"close","issue":"{uid}","data":{{"claim":"{claim_id}","reason":"peer later"}}}}"#
    );
    std::fs::write(race_dir.join("000001.jsonl"), format!("{losing_close}\n")).unwrap();
    b.bead(["sync"]);

    let closed = a
        .bead([
            "close",
            &claimed_blocker,
            "-r",
            "mine",
            "--actor",
            "same-owner",
        ])
        .unwrap();
    assert!(
        closed[0].get("superseded").is_none(),
        "winning same-owner close must not be marked superseded: {closed:?}"
    );
    assert!(
        json_ids(&closed[0]["unblocked"]).contains(&claimed_waiter),
        "winning same-owner close must keep unblocked feedback: {closed:?}"
    );
}

#[test]
fn batch_close_attributes_inherited_unblocking_to_closed_parent() {
    let sandbox = crate::sandbox();
    let a = init_machine(&sandbox, "a");

    let ext = create(&a, &["External open blocker"]);
    let parent = create(&a, &["Blocked parent"]);
    let child = create(&a, &["Child inheriting blocker", "--parent", &parent]);
    let unrelated = create(&a, &["Unrelated sibling"]);
    a.bead(["dep", "add", &parent, &ext]);

    let closed = a
        .bead(["close", &parent, &unrelated, "-r", "done"])
        .unwrap();
    let rows = closed.as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert!(
        json_ids(&rows[0]["unblocked"]).contains(&child),
        "closing parent that severed inherited blocker must own child's unblocked row: {rows:?}"
    );
    assert!(
        rows[1].get("unblocked").is_none(),
        "unrelated last close must not steal parent-severed unblocked row: {rows:?}"
    );
}

#[test]
fn invalid_accepted_attempt_is_not_retryable_and_uncontested_explains_exclusion() {
    let sandbox = crate::sandbox();
    let a = crate::rust_only(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    let b = Machine::new(&sandbox, "b");

    let key = create(&a, &["Attempt target"]);
    a.bead(["sync"]);
    let claim = ["claim", &key, "--json"];
    let crashed = a
        .cmd(claim)
        .env("BEAD_FAILPOINTS", "ownership.before-publish=exit(98)")
        .run();
    assert_eq!(crashed.returncode(), 98, "{}", crashed.stderr);

    let info_a = a.bead(["info"]).unwrap();
    let ws_a = PathBuf::from(info_a["path"].as_str().unwrap());
    let machine_a = info_a["machine"].as_str().unwrap();
    let pending_dir = ws_a.join("pending");
    let receipt = std::fs::read_dir(&pending_dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.extension().and_then(|e| e.to_str()) == Some("command"))
        .expect("pending receipt exists");
    let attempt_id = receipt.file_stem().unwrap().to_str().unwrap().to_owned();
    let _ = std::fs::remove_file(pending_dir.join(format!("{attempt_id}.json")));
    let claims_dir = ws_a.join("events").join(machine_a).join("claims");
    std::fs::create_dir_all(&claims_dir).unwrap();
    std::fs::write(claims_dir.join(format!("{attempt_id}.json")), "{}\n").unwrap();

    let broken = a.run(claim);
    assert_eq!(broken.returncode(), 1, "{}", broken.stdout);
    assert_eq!(code(&broken), "UNRESOLVED");
    let err_json = parse_json(&broken.stderr).unwrap();
    assert_eq!(
        err_json["error"]["retryable"],
        Json::Bool(false),
        "corrupt accepted attempt must not be marked retryable: {err_json:?}"
    );
    assert!(
        err_json["error"]["hint"]
            .as_str()
            .is_some_and(|h| h.contains("will not repair it")),
        "corrupt accepted attempt must not prescribe bead sync retry: {err_json:?}"
    );

    b.bead(["sync"]);
    let epic = create(&b, &["Contested epic", "--type", "epic"]);
    let peer_task = create(&b, &["Peer task", "--parent", &epic]);
    let sib_task = create(&b, &["Sibling task", "--parent", &epic]);
    let grand = create(&b, &["Grandchild task", "--parent", &sib_task]);
    b.bead(["claim", &peer_task]);

    let c = crate::rust_only(&sandbox, "c");
    c.bead(["sync"]);
    let uncontested_json = c.bead(["ready", &epic, "--uncontested"]).unwrap();
    assert!(
        uncontested_json.as_array().unwrap().is_empty(),
        "epic, sibling, and grandchild must all be excluded under --uncontested: {uncontested_json:?}"
    );
    let _ = grand;

    let ready_human = c.run(["ready", &epic, "--uncontested"]);
    assert_eq!(ready_human.returncode(), 0, "{}", ready_human.stderr);
    assert!(
        ready_human
            .stdout
            .contains("in contested epics (--uncontested)"),
        "ready --uncontested must explain contested exclusion: {}",
        ready_human.stdout
    );
    assert!(
        !ready_human.stdout.contains("not open or disputed"),
        "contested open tasks must not be labeled not open or disputed: {}",
        ready_human.stdout
    );

    let next_human = c.run(["claim", "--next", &epic, "--uncontested"]);
    assert_eq!(next_human.returncode(), 0, "{}", next_human.stderr);
    assert!(
        next_human
            .stdout
            .contains("in contested epics (--uncontested)"),
        "claim --next --uncontested must explain contested exclusion: {}",
        next_human.stdout
    );
}

#[test]
fn tree_spine_with_side_leaves_into_diamond_and_cursor_log_delta_are_exact() {
    let sandbox = crate::sandbox();
    let a = init_machine(&sandbox, "a");

    let u0 = create(&a, &["Spine 0", "--type", "epic"]);
    let s0 = create(&a, &["Side 0", "--parent", &u0]);
    let u1 = create(&a, &["Spine 1", "--parent", &u0]);
    let s1 = create(&a, &["Side 1", "--parent", &u1]);
    let u2 = create(&a, &["Spine 2", "--parent", &u1]);
    let s2 = create(&a, &["Side 2", "--parent", &u2]);
    let d_top = create(&a, &["Diamond top", "--parent", &u2]);
    let dl = create(&a, &["Diamond left", "--parent", &d_top]);
    let dr = create(&a, &["Diamond right", "--parent", &d_top]);
    let d_bot = create(&a, &["Diamond bottom", "--parent", &dl]);
    a.bead(["dep", "add", &d_bot, &dr, "--type", "parent-child"]);

    a.bead(["close", &s0]);
    a.bead(["close", &s2]);
    a.bead(["close", &dl]);
    a.bead(["close", &d_bot]);
    let _ = s1;

    let tree = a.bead(["tree", &u0, "--all"]).unwrap();
    let nodes = tree["nodes"].as_array().unwrap();
    for (key, expected) in [
        (u0.as_str(), (4, 9)),
        (u1.as_str(), (3, 7)),
        (u2.as_str(), (3, 5)),
        (d_top.as_str(), (2, 3)),
        (dl.as_str(), (1, 1)),
        (dr.as_str(), (1, 1)),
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
    let empty_delta = a.bead(["log", "--since", &cursor]).unwrap();
    assert!(
        empty_delta.as_array().unwrap().is_empty(),
        "empty cursor delta must return no rows: {empty_delta:?}"
    );
    let empty_verbose = a.bead(["log", "-v", "--since", &cursor]).unwrap();
    assert!(
        empty_verbose.as_array().unwrap().is_empty(),
        "empty verbose cursor delta must return no rows: {empty_verbose:?}"
    );

    a.bead(["comments", "add", &u0, "delta check"]);
    let one_delta = a.bead(["log", "-v", "--since", &cursor]).unwrap();
    let rows = one_delta.as_array().unwrap();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert!(
        rows[0]["summary"]
            .as_str()
            .is_some_and(|s| s.contains("delta check")),
        "{rows:?}"
    );
}

#[test]
fn resolve_human_output_reports_observed_value_after_concurrent_local_update() {
    let sandbox = crate::sandbox();
    let a = crate::rust_only(&sandbox, "a");
    let b = crate::rust_only(&sandbox, "b");
    a.bead(["init", "--prefix", "ex"]);
    let key = create(&a, &["Disputed title"]);
    b.bead(["sync"]);

    a.bead(["update", &key, "--title", "From A", "--offline"]);
    b.bead(["update", &key, "--title", "From B", "--offline"]);
    a.bead(["sync"]);
    b.bead(["sync"]);
    a.bead(["sync"]);

    let gate = Gate::new(&sandbox, "resolve-post-read");
    let failpoint = format!("projection.read@nth(2)={}", gate.action());
    let (resolved, met) = beside(
        || {
            a.cmd(["resolve", &key, "--value", "Settled first", "--offline"])
                .env("BEAD_FAILPOINTS", &failpoint)
                .run()
        },
        |finished| {
            gate.meet(finished, || {
                a.bead(["update", &key, "--title", "Later local title", "--offline"]);
            })
        },
    );
    assert!(met.is_some(), "resolve never reached post-lock read gate");
    assert_eq!(resolved.returncode(), 0, "{}", resolved.stderr);
    assert!(
        resolved
            .stdout
            .contains(&format!("✓ Resolved {key} (title = \"Later local title\")")),
        "human resolve output must report observed post-read value: {}",
        resolved.stdout
    );
}
