use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use beadroll_test_support::{Json, code, parse_json, path_text, within};

use super::{board_dir, init_board, join_board, post_msg, reply_msg};

fn sync_board(work: &Path, home: &Path, alias: &str) {
    crate::sandbox()
        .cmd(["board", "sync", "--board", alias])
        .cwd(work)
        .env("BEAD_HOME", home)
        .expect_json();
}

fn reply_offline(
    work: &Path,
    home: &Path,
    alias: &str,
    tid: &str,
    body: &str,
    handle: &str,
) -> String {
    crate::sandbox()
        .cmd([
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
        .cwd(work)
        .env("BEAD_HOME", home)
        .expect_json()["id"]
        .as_str()
        .unwrap()
        .to_owned()
}

#[test]
fn board_wait_validates_flags_and_rejects_invalid_combinations() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-wait-flags");
    let env = init_board(&root, "alpha", "alp");
    let opened = post_msg(&env.work, &env.home, "alpha", "eng", "hello", "alice");
    let tid = opened["id"].as_str().unwrap();

    let run = |args: &[&str]| {
        sandbox
            .cmd(args)
            .cwd(&env.work)
            .env("BEAD_HOME", &env.home)
            .run_json()
    };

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
    let env = init_board(&sandbox.root().join("board-ambiguous-ids"), "alpha", "alp");
    let dir = board_dir(&env.work, &env.home, "alpha");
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
    append_raw_events(&env.home, &dir, replica, &[a, b]);
    let raw = "alp-hmh8btw";
    let check = |kind: &str, args: &[&str]| {
        let run = sandbox
            .cmd(args)
            .cwd(&env.work)
            .env("BEAD_HOME", &env.home)
            .run_json();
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
        for (candidate, (id, uid)) in candidates
            .iter()
            .zip([("alp-hmh8btwl", first), ("alp-hmh8btwq", second)])
        {
            assert_eq!(candidate["id"].as_str(), Some(id));
            assert_eq!(candidate["uid"].as_str(), Some(uid));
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
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-wait-single");
    let env = init_board(&root, "alpha", "alp");
    let opened = post_msg(&env.work, &env.home, "alpha", "eng", "initial", "alice");
    let tid = opened["id"].as_str().unwrap().to_owned();

    let timed_out = sandbox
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
        .cwd(&env.work)
        .env("BEAD_HOME", &env.home)
        .run_json();
    assert_eq!(timed_out.returncode(), 1);
    assert_eq!(code(&timed_out), "TIMEOUT");

    let gate = root.join("wait-seed-gate");
    let gate_ready = root.join("wait-seed-gate.ready");
    let gate_go = root.join("wait-seed-gate.go");
    let mut cmd = sandbox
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
            "10s",
            "--as",
            "georg",
            "--json",
        ])
        .cwd(&env.work)
        .env("BEAD_HOME", &env.home)
        .env(
            "BEAD_FAILPOINTS",
            format!("wait.after-initial-seed=pause-until({})", path_text(&gate)),
        )
        .command();
    let child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    within(Duration::from_secs(5), || gate_ready.exists());
    let reply = reply_msg(&env.work, &env.home, "alpha", &tid, "follow-up", "bob");
    let reply_id = reply["id"].as_str().unwrap();
    std::fs::write(&gate_go, b"").unwrap();

    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let doc = parse_json(&String::from_utf8(output.stdout).unwrap()).unwrap();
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
    let env_a = init_board(&root, "alpha", "alp");
    let work_b = root.join("work-b");
    let home_b = root.join("home-b");
    join_board(&env_a.remote, &work_b, &home_b, "alpha");

    let opened = post_msg(&env_a.work, &env_a.home, "alpha", "eng", "root", "alice");
    let tid = opened["id"].as_str().unwrap().to_owned();
    let ancestor = reply_msg(&env_a.work, &env_a.home, "alpha", &tid, "ancestor", "alice");
    let ancestor_id = ancestor["id"].as_str().unwrap().to_owned();

    // Sync B so both replicas share root + ancestor, then reply offline concurrently.
    sync_board(&work_b, &home_b, "alpha");
    let anchor_id = reply_offline(
        &env_a.work,
        &env_a.home,
        "alpha",
        &tid,
        "anchor-branch",
        "alice",
    );
    let concurrent_id = reply_offline(&work_b, &home_b, "alpha", &tid, "concurrent-branch", "bob");

    sync_board(&env_a.work, &env_a.home, "alpha");
    sync_board(&work_b, &home_b, "alpha");
    sync_board(&env_a.work, &env_a.home, "alpha");

    // `--after anchor_id` skips root, ancestor, and anchor itself while matching the concurrent reply.
    let doc = sandbox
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
        .cwd(&env_a.work)
        .env("BEAD_HOME", &env_a.home)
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
    let env_a = init_board(&root, "alpha", "alp");
    let work_b = root.join("work-b");
    let home_b = root.join("home-b");
    join_board(&env_a.remote, &work_b, &home_b, "alpha");

    let run_b = |args: &[&str]| sandbox.cmd(args).cwd(&work_b).env("BEAD_HOME", &home_b);
    let offline_tid = run_b(&[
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

    let remote_post = post_msg(
        &env_a.work,
        &env_a.home,
        "alpha",
        "eng",
        "remote ping @bob",
        "alice",
    );
    let remote_tid = remote_post["id"].as_str().unwrap();

    let b_dir = board_dir(&work_b, &home_b, "alpha");
    let meta_path = home_b.join(".boards").join(&b_dir).join("meta.json");
    if meta_path.exists() {
        std::fs::remove_file(&meta_path).unwrap();
    }

    let got = run_b(&[
        "board",
        "wait",
        "--inbox",
        "--board",
        "alpha",
        "--interval",
        "50ms",
        "--timeout",
        "5s",
        "--as",
        "bob",
    ])
    .expect_json();
    assert!(
        event_thread_ids(&got).contains(&remote_tid),
        "wait must pull remote post: {got:?}"
    );

    // Sync Machine A and verify B's offline post was NEVER pushed by `wait` (PullOnly)!
    sync_board(&env_a.work, &env_a.home, "alpha");
    let a_read = sandbox
        .cmd(["board", "read", &offline_tid, "--board", "alpha"])
        .cwd(&env_a.work)
        .env("BEAD_HOME", &env_a.home)
        .run_json();
    assert_eq!(
        code(&a_read),
        "THREAD_NOT_FOUND",
        "wait must never push: {a_read:?}"
    );

    // Remove remote and verify `--local` reads local-only posts with `stale: false`.
    std::fs::remove_dir_all(&env_a.remote).unwrap();
    let local_got = run_b(&[
        "board",
        "wait",
        "--inbox",
        "--board",
        "alpha",
        "--local",
        "--timeout",
        "5s",
        "--as",
        "carol",
    ])
    .expect_json();
    assert_eq!(local_got["stale"], Json::Bool(false), "{local_got:?}");
    assert!(
        event_thread_ids(&local_got).contains(&offline_tid.as_str()),
        "--local must see local posts: {local_got:?}"
    );
}
