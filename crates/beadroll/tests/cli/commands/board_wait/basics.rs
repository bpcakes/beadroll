use beadroll_test_support::{Gate, Json, code, parse_json, path_text};

use super::{BoardEnv, inbox_wait, init_board, join_board};

fn sync_board(env: &BoardEnv<'_>, alias: &str) {
    env.cmd(["board", "sync", "--board", alias]).expect_json();
}

fn reply_offline(env: &BoardEnv<'_>, alias: &str, tid: &str, body: &str, handle: &str) -> String {
    env.cmd([
        "board",
        "reply",
        tid,
        body,
        "--board",
        alias,
        "--as",
        handle,
        "--offline",
    ])
    .expect_json()["id"]
        .as_str()
        .unwrap()
        .to_owned()
}

#[test]
fn board_wait_validates_flags_and_rejects_invalid_combinations() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-wait-flags");
    let env = init_board(&sandbox, &root, "alpha", "alp");
    let opened = env.post_msg("alpha", "eng", "hello", "alice");
    let tid = opened["id"].as_str().unwrap();

    let run = |args: &[&str]| env.cmd(args).run_json();

    assert_eq!(
        code(&run(&["board", "wait", "--interval", "0"])),
        "VALIDATION"
    );
    assert_eq!(
        code(&run(&["board", "wait", "--timeout", "0"])),
        "VALIDATION"
    );
    assert_eq!(
        code(&run(&["board", "wait", "--board", "alpha", "--all-boards"])),
        "USAGE"
    );
    assert_eq!(
        code(&run(&["board", "wait", "--inbox", "--channel", "eng"])),
        "USAGE"
    );
    assert_eq!(
        code(&run(&["board", "wait", "--inbox", "--after", tid])),
        "USAGE"
    );
    assert_eq!(
        code(&run(&["board", "wait", "--channel", "eng", "--after", tid])),
        "USAGE"
    );
    assert_eq!(
        code(&run(&["board", "wait", "--all-boards", "--after", tid])),
        "USAGE"
    );
    assert_eq!(code(&run(&["board", "wait", "--after", tid])), "USAGE");
    assert_eq!(code(&run(&["board", "wait", "--mine"])), "USAGE");
    assert_eq!(
        code(&run(&["board", "wait", "--channel", "eng", "--mine"])),
        "USAGE"
    );
    assert_eq!(
        code(&run(&["board", "wait", "--thread", tid, "--mine"])),
        "USAGE"
    );
    let cursor_path = root.join("cursor.json");
    assert_eq!(
        code(&run(&[
            "board",
            "wait",
            "--thread",
            tid,
            "--after",
            tid,
            "--cursor-file",
            path_text(&cursor_path),
        ])),
        "USAGE"
    );
    assert_eq!(
        code(&run(&["board", "wait", "--all-boards", "--thread", tid])),
        "USAGE"
    );
    assert_eq!(
        code(&run(&[
            "board",
            "wait",
            "--thread",
            "alp-zzzzzzzz",
            "--local"
        ])),
        "THREAD_NOT_FOUND"
    );
    assert_eq!(
        code(&run(&[
            "board",
            "wait",
            "--thread",
            tid,
            "--after",
            "m-zzzzzzzz",
            "--local"
        ])),
        "MESSAGE_NOT_FOUND"
    );
}

#[test]
fn board_wait_read_and_writes_report_the_same_ambiguous_id_candidates() {
    use super::regressions_monotonic::{alice_actor, append_raw_events};
    use beadroll_core::board::{BoardEvent, BoardOp};
    use beadroll_core::id::{EventId, ReplicaId};

    let sandbox = crate::sandbox();
    let env = init_board(
        &sandbox,
        &sandbox.root().join("board-ambiguous-ids"),
        "alpha",
        "alp",
    );
    let dir = env.board_dir("alpha");
    let replica = ReplicaId::parse("a1b2c3d4").unwrap();
    let first = "01950000-0001-7000-8000-000000005f20";
    let second = "01950000-0001-7000-8000-000000089db0";
    let open = |uid: &str, deps| BoardEvent {
        id: EventId::parse(uid).unwrap(),
        replica,
        deps,
        actor: alice_actor(),
        op: BoardOp::ThreadOpen {
            channel: "eng".to_owned(),
            kind: "fyi".to_owned(),
            body: "test".to_owned(),
            awaiting: vec![],
        },
    };
    let a = open(first, vec![]);
    let b = open(second, vec![a.id]);
    append_raw_events(&dir, replica, &[a, b]);
    let raw = "alp-hmh8btw";
    let check = |kind: &str, args: &[&str]| {
        let run = env.cmd(args).run_json();
        run.assert_exit(1).assert_error_code("AMBIGUOUS_ID");
        let doc = parse_json(&run.stderr).unwrap();
        assert_eq!(
            doc["error"]["message"],
            Json::from(format!(
                "ambiguous {kind} id {raw:?}; pass a longer prefix or full UUID"
            ))
        );
        let details = &doc["error"]["details"];
        assert_eq!(details["input"].as_str(), Some(raw));
        let candidates = details["candidates"].as_array().unwrap();
        assert_eq!(candidates.len(), 2);
        let human = env.cmd(args).run();
        human.assert_exit(1);
        for (candidate, (id, uid)) in candidates
            .iter()
            .zip([("alp-hmh8btwl", first), ("alp-hmh8btwq", second)])
        {
            assert_eq!(candidate["id"].as_str(), Some(id));
            assert_eq!(candidate["uid"].as_str(), Some(uid));
            assert!(
                human.stderr.contains(&format!("Candidate: {id} ({uid})")),
                "{}",
                human.stderr
            );
        }
    };
    check("thread", &["board", "read", raw, "--local"]);
    check(
        "thread",
        &["board", "reply", raw, "ok", "--offline", "--as", "alice"],
    );
    check(
        "message",
        &["board", "retract", raw, "--offline", "--as", "alice"],
    );
    check(
        "message",
        &[
            "board",
            "wait",
            "--thread",
            first,
            "--after",
            raw,
            "--local",
            "--timeout",
            "2s",
        ],
    );
}

#[test]
fn board_wait_single_batch_excludes_existing_and_returns_new_reply() {
    let (sandbox, machine) = crate::fresh_this_build_machine("watch");
    let root = sandbox.root().join("board-wait-single");
    let env = init_board(&sandbox, &root, "alpha", "alp");
    let opened = env.post_msg("alpha", "eng", "initial", "alice");
    let tid = opened["id"].as_str().unwrap().to_owned();

    let timed_out = env
        .cmd([
            "board",
            "wait",
            "--thread",
            &tid,
            "--board",
            "alpha",
            "--local",
            "--interval",
            "50ms",
            "--timeout",
            "200ms",
            "--as",
            "georg",
        ])
        .run_json();
    assert_eq!(timed_out.returncode(), 1);
    assert_eq!(code(&timed_out), "TIMEOUT");

    let gate = Gate::new(&sandbox, "seed");
    let cmd = env.cli.pinned(
        &machine,
        [
            "board",
            "wait",
            "--thread",
            &tid,
            "--board",
            "alpha",
            "--local",
            "--interval",
            "50ms",
            "--timeout",
            "10s",
            "--as",
            "georg",
            "--json",
        ],
    );
    let (run, reply) = gate.run_at("wait.after-initial-seed", cmd, || {
        env.reply_msg("alpha", &tid, "follow-up", "bob")
    });
    let reply_id = reply["id"].as_str().unwrap();
    let doc = run.assert_json();
    assert_eq!(doc["count"].as_i64(), Some(1), "{doc:?}");
    let ev = &doc["events"][0];
    assert_eq!(ev["type"].as_str(), Some("message"));
    assert_eq!(ev["id"].as_str(), Some(reply_id));
    assert_eq!(ev["body"].as_str(), Some("follow-up"));
}

#[test]
fn board_wait_after_skips_ancestors_and_matches_concurrent_and_later_replies() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-wait-after");
    let env_a = init_board(&sandbox, &root, "alpha", "alp");
    let work_b = root.join("work-b");
    let home_b = root.join("home-b");
    let env_b = join_board(&sandbox, &env_a.remote, work_b, home_b, "alpha");

    let opened = env_a.post_msg("alpha", "eng", "root", "alice");
    let tid = opened["id"].as_str().unwrap().to_owned();
    let ancestor = env_a.reply_msg("alpha", &tid, "ancestor", "alice");
    let ancestor_id = ancestor["id"].as_str().unwrap().to_owned();

    // Sync B so both replicas share root + ancestor, then reply offline concurrently.
    sync_board(&env_b, "alpha");
    let anchor_id = reply_offline(&env_a, "alpha", &tid, "anchor-branch", "alice");
    let concurrent_id = reply_offline(&env_b, "alpha", &tid, "concurrent-branch", "bob");

    sync_board(&env_a, "alpha");
    sync_board(&env_b, "alpha");
    sync_board(&env_a, "alpha");

    // `--after anchor_id` skips root, ancestor, and anchor itself while matching the concurrent reply.
    let doc = env_a
        .cmd([
            "board",
            "wait",
            "--thread",
            &tid,
            "--after",
            &anchor_id,
            "--board",
            "alpha",
            "--local",
            "--timeout",
            "5s",
            "--as",
            "georg",
        ])
        .expect_json();
    let ids: Vec<&str> = doc["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["id"].as_str())
        .collect();
    assert!(
        ids.contains(&concurrent_id.as_str()),
        "concurrent reply must match: {doc:?}"
    );
    assert!(
        !ids.contains(&tid.as_str()),
        "root must be skipped: {doc:?}"
    );
    assert!(
        !ids.contains(&ancestor_id.as_str()),
        "ancestor must be skipped: {doc:?}"
    );
    assert!(
        !ids.contains(&anchor_id.as_str()),
        "anchor itself must be skipped: {doc:?}"
    );
}

fn event_thread_ids(doc: &Json) -> Vec<&str> {
    doc["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["thread_id"].as_str())
        .collect()
}

#[test]
fn board_wait_local_skips_network_and_pull_only_never_pushes_offline_posts() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-wait-local-pull");
    let env_a = init_board(&sandbox, &root, "alpha", "alp");
    let work_b = root.join("work-b");
    let home_b = root.join("home-b");
    let env_b = join_board(&sandbox, &env_a.remote, work_b, home_b, "alpha");

    let offline_tid = env_b
        .cmd([
            "board",
            "post",
            "eng",
            "offline-local-only",
            "--board",
            "alpha",
            "--as",
            "bob",
            "--offline",
        ])
        .expect_json()["id"]
        .as_str()
        .unwrap()
        .to_owned();

    let remote_post = env_a.post_msg("alpha", "eng", "remote ping @bob", "alice");
    let remote_tid = remote_post["id"].as_str().unwrap();

    let meta_path = env_b.board_dir("alpha").join("meta.json");
    if meta_path.exists() {
        std::fs::remove_file(&meta_path).unwrap();
    }

    let got = env_b
        .cmd(inbox_wait(
            "alpha",
            "bob",
            ["--interval", "50ms", "--timeout", "5s"],
        ))
        .expect_json();
    assert!(
        event_thread_ids(&got).contains(&remote_tid),
        "wait must pull remote post: {got:?}"
    );

    // Sync Machine A and verify B's offline post was NEVER pushed by `wait` (PullOnly)!
    sync_board(&env_a, "alpha");
    let a_read = env_a
        .cmd(["board", "read", &offline_tid, "--board", "alpha"])
        .run_json();
    assert_eq!(
        code(&a_read),
        "THREAD_NOT_FOUND",
        "wait must never push: {a_read:?}"
    );

    // Remove remote and verify `--local` reads local-only posts with `stale: false`.
    std::fs::remove_dir_all(&env_a.remote).unwrap();
    let local_got = env_b
        .cmd(inbox_wait("alpha", "carol", ["--local", "--timeout", "5s"]))
        .expect_json();
    assert_eq!(local_got["stale"], Json::Bool(false), "{local_got:?}");
    assert!(
        event_thread_ids(&local_got).contains(&offline_tid.as_str()),
        "--local must see local posts: {local_got:?}"
    );
}

#[test]
fn board_wait_inbox_mine_ignores_uninvolved_threads_and_enforces_cursor_file_scope() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-wait-inbox-mine");
    let env = init_board(&sandbox, &root, "alpha", "alp");

    let chatter = env.post_msg("alpha", "eng", "uninvolved chatter", "alice");
    let chatter_tid = chatter["id"].as_str().unwrap().to_owned();
    env.post_msg("alpha", "repo/eng", "project channel chatter", "alice");

    let timed_out = env
        .cmd([
            "board",
            "wait",
            "--inbox",
            "--mine",
            "--board",
            "alpha",
            "--local",
            "--interval",
            "50ms",
            "--timeout",
            "150ms",
            "--as",
            "georg",
        ])
        .env("BEAD_PROJECT", "repo")
        .run_json();
    assert_eq!(timed_out.returncode(), 1);
    assert_eq!(code(&timed_out), "TIMEOUT");

    let cursor_path = root.join("mine-cursor.json");
    let direct = env.post_msg("alpha", "eng", "direct ping @georg", "alice");
    let direct_tid = direct["id"].as_str().unwrap();

    let first = env
        .cmd([
            "board",
            "wait",
            "--inbox",
            "--mine",
            "--board",
            "alpha",
            "--local",
            "--cursor-file",
            path_text(&cursor_path),
            "--timeout",
            "2s",
            "--as",
            "georg",
        ])
        .env("BEAD_PROJECT", "repo")
        .expect_json();
    assert_eq!(event_thread_ids(&first), vec![direct_tid]);
    assert_eq!(first["mode"].as_str(), Some("inbox_mine"));
    assert!(
        std::fs::read_to_string(&cursor_path)
            .unwrap()
            .contains(r#""mode": "inbox_mine""#)
    );

    // Using an inbox:mine cursor file without --mine is rejected with VALIDATION.
    let mismatch = env
        .cmd([
            "board",
            "wait",
            "--inbox",
            "--board",
            "alpha",
            "--local",
            "--cursor-file",
            path_text(&cursor_path),
            "--timeout",
            "2s",
            "--as",
            "georg",
        ])
        .run_json();
    mismatch.assert_exit(1).assert_error_code("VALIDATION");

    // Mentioning @georg on the earlier uninvolved thread wakes --inbox --mine with full thread context.
    let reply = env.reply_msg("alpha", &chatter_tid, "looping @georg in now", "bob");
    let reply_id = reply["id"].as_str().unwrap();
    let second = env
        .cmd([
            "board",
            "wait",
            "--inbox",
            "--mine",
            "--board",
            "alpha",
            "--local",
            "--cursor-file",
            path_text(&cursor_path),
            "--timeout",
            "2s",
            "--as",
            "georg",
        ])
        .env("BEAD_PROJECT", "repo")
        .expect_json();
    let ids: Vec<&str> = second["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["id"].as_str())
        .collect();
    assert_eq!(ids, vec![chatter_tid.as_str(), reply_id]);
}
