use std::io::Read as _;
use std::path::Path;
use std::process::{ChildStdout, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use beadroll_core::board::{BoardCaller, BoardEvent, BoardOp, ClearAwaiting, ThreadAwaitDelta};
use beadroll_core::id::{EventId, ReplicaId};
use beadroll_store::{Clock, cursor_file_name, layout, uuid7};
use beadroll_test_support::{Json, code, exited_within, git, parse_json, path_text};

use super::regressions_monotonic::{alice_actor, append_raw_events};
use super::{board_dir, init_board, post_msg, reply_msg, spawn_stderr_drain};

fn run_cmd(work: &Path, home: &Path, args: &[&str]) -> Json {
    crate::sandbox()
        .cmd(args)
        .cwd(work)
        .env("BEAD_HOME", home)
        .expect_json()
}

fn read_one_line(stdout: &mut ChildStdout) -> String {
    let mut bytes = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        let n = stdout.read(&mut byte).expect("read stdout byte");
        assert!(n > 0, "unexpected EOF before NDJSON line");
        if byte[0] == b'\n' {
            break;
        }
        bytes.push(byte[0]);
    }
    String::from_utf8(bytes).expect("UTF-8 line")
}

fn append_compound_ask_and_blocker(home: &Path, dir: &str, thread_uid: EventId, dep: EventId) {
    let binding: Json = parse_json(
        &std::fs::read_to_string(home.join(".boards").join(dir).join("binding.json")).unwrap(),
    )
    .unwrap();
    let replica = ReplicaId::parse(binding["replica"].as_str().unwrap()).unwrap();
    append_raw_events(
        home,
        dir,
        replica,
        &[BoardEvent {
            id: uuid7(&Clock::system()),
            replica,
            deps: vec![dep],
            actor: alice_actor(),
            op: BoardOp::ThreadAwait {
                thread_uid,
                delta: ThreadAwaitDelta {
                    await_replace: None,
                    await_add: vec!["georg".to_owned()],
                    await_clear: ClearAwaiting::Keep,
                    kind: Some("blocker".to_owned()),
                },
            },
        }],
    );
}

fn wait_inbox_cursor(
    work: &Path,
    home: &Path,
    cursor_path: &Path,
    timeout: &str,
) -> beadroll_test_support::Run {
    crate::sandbox()
        .cmd([
            "board",
            "wait",
            "--inbox",
            "--board",
            "alpha",
            "--local",
            "--cursor-file",
            path_text(cursor_path),
            "--interval",
            "50ms",
            "--timeout",
            timeout,
            "--as",
            "georg",
        ])
        .cwd(work)
        .env("BEAD_HOME", home)
        .run_json()
}

#[test]
fn private_wait_acknowledges_only_the_visible_part_of_a_compound_ask() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("compound-before-wait");
    let env = init_board(&root, "alpha", "alp");
    let cursor = root.join("watch.json");
    let wait = |timeout| wait_inbox_cursor(&env.work, &env.home, &cursor, timeout);
    post_msg(&env.work, &env.home, "alpha", "eng", "earlier", "alice");
    assert_eq!(wait("3s").assert_json()["count"].as_i64(), Some(1));

    let opened = post_msg(&env.work, &env.home, "alpha", "eng", "request", "georg");
    let tid = opened["id"].as_str().unwrap();
    let uid = EventId::parse(opened["uid"].as_str().unwrap()).unwrap();
    let dir = board_dir(&env.work, &env.home, "alpha");
    append_compound_ask_and_blocker(&env.home, &dir, uid, uid);
    let run = |args: &[&str]| run_cmd(&env.work, &env.home, args);
    let reply = run(&[
        "board",
        "reply",
        tid,
        "done",
        "--clear-awaiting",
        "--as",
        "bob",
        "--offline",
    ]);
    let first = wait("3s").assert_json();
    let events = first["events"].as_array().unwrap();
    let kinds: Vec<_> = events.iter().map(|e| e["type"].as_str().unwrap()).collect();
    assert_eq!(kinds, ["escalate", "message"]);
    let op_id = events[0]["uid"].as_str().unwrap();
    assert_eq!(code(&wait("300ms")), "TIMEOUT");

    let mid = reply["id"].as_str().unwrap();
    run(&["board", "retract", mid, "--as", "bob", "--offline"]);
    let resumed = wait("3s").assert_json();
    assert_eq!(resumed["count"].as_i64(), Some(1), "{resumed:?}");
    assert_eq!(resumed["events"][0]["type"].as_str(), Some("await"));
    assert_eq!(resumed["events"][0]["uid"].as_str(), Some(op_id));
    assert_eq!(code(&wait("300ms")), "TIMEOUT");
}

#[test]
fn board_wait_compound_epipe_skips_duplicate_escalate_when_await_discharged_before_resume() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-wait-compound-discharged");
    let env = init_board(&root, "alpha", "alp");
    let cursor_path = root.join("compound-discharged.json");

    let opened = post_msg(&env.work, &env.home, "alpha", "eng", "base", "alice");
    let tid = opened["id"].as_str().unwrap().to_owned();
    let thread_uid = EventId::parse(opened["uid"].as_str().unwrap()).unwrap();
    // Make georg a participant so standalone Escalated ops are inbox-visible.
    let rep = reply_msg(&env.work, &env.home, "alpha", &tid, "watching", "georg");
    let last_uid = EventId::parse(rep["uid"].as_str().unwrap()).unwrap();
    run_cmd(
        &env.work,
        &env.home,
        &["board", "inbox", "--board", "alpha", "--as", "georg"],
    );

    let dir = board_dir(&env.work, &env.home, "alpha");
    append_compound_ask_and_blocker(&env.home, &dir, thread_uid, last_uid);

    let mut child = sandbox
        .cmd([
            "board",
            "wait",
            "--inbox",
            "--board",
            "alpha",
            "--local",
            "--stream",
            "--cursor-file",
            path_text(&cursor_path),
            "--interval",
            "50ms",
            "--timeout",
            "15s",
            "--as",
            "georg",
        ])
        .cwd(&env.work)
        .env("BEAD_HOME", &env.home)
        .command()
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    let (err_tx, err_rx) = mpsc::channel();
    let _err_thread = spawn_stderr_drain(stderr, err_tx);

    let line1: Json = parse_json(&read_one_line(&mut stdout)).unwrap();
    assert_eq!(line1["type"].as_str(), Some("escalate"), "{line1:?}");
    drop(stdout);
    let status = exited_within(&mut child, Duration::from_secs(10)).expect("exit on EPIPE");
    let _ = err_rx.recv_timeout(Duration::from_secs(5));
    assert_eq!(status.code(), Some(0));

    // Before resuming, georg answers from another device (discharging the await tag) AND
    // supersedes kind (making it unclassified); resume MUST NOT emit a duplicate `escalate`!
    let answer = reply_msg(&env.work, &env.home, "alpha", &tid, "handled", "georg");
    let answer_id = answer["id"].as_str().unwrap().to_owned();
    run_cmd(
        &env.work,
        &env.home,
        &[
            "board", "escalate", &tid, "--kind", "question", "--board", "alpha", "--as", "georg",
        ],
    );
    let resumed = wait_inbox_cursor(&env.work, &env.home, &cursor_path, "1s");
    assert_eq!(
        code(&resumed),
        "TIMEOUT",
        "already-flushed escalate must not duplicate after await is discharged: {resumed:?}"
    );

    // Retracting georg's answer reactivates the unflushed await: resuming MUST deliver ONLY await!
    run_cmd(
        &env.work,
        &env.home,
        &[
            "board",
            "retract",
            &answer_id,
            "reconsider",
            "--board",
            "alpha",
            "--as",
            "georg",
        ],
    );
    let reactivated_run = wait_inbox_cursor(&env.work, &env.home, &cursor_path, "5s");
    assert_eq!(reactivated_run.returncode(), 0, "{reactivated_run:?}");
    let reactivated: Json = parse_json(&reactivated_run.stdout).unwrap();
    let types: Vec<&str> = reactivated["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["type"].as_str())
        .collect();
    assert_eq!(
        types,
        vec!["await"],
        "reactivated compound op must deliver only the unflushed await: {reactivated:?}"
    );
}

#[test]
fn board_wait_per_board_handle_works_without_valid_os_login_with_and_without_cursor_file() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-wait-per-board-no-login");
    let env = init_board(&root, "alpha", "alp");
    let cursor_path = root.join("per-board-cursor.json");

    run_cmd(
        &env.work,
        &env.home,
        &["board", "config", "--board", "alpha", "--handle", "georg-a"],
    );
    post_msg(
        &env.work,
        &env.home,
        "alpha",
        "eng",
        "ping @georg-a",
        "alice",
    );

    // Without `--cursor-file` and with invalid OS logins (`LOGNAME=all`, `USER=---`).
    let without = sandbox
        .cmd([
            "board",
            "wait",
            "--inbox",
            "--board",
            "alpha",
            "--local",
            "--timeout",
            "5s",
        ])
        .cwd(&env.work)
        .env("BEAD_HOME", &env.home)
        .env("LOGNAME", "all")
        .env("USER", "---")
        .expect_json();
    assert_eq!(without["count"].as_i64(), Some(1), "{without:?}");

    // With `--cursor-file` and the same invalid OS logins.
    let with_cursor = sandbox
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
            "5s",
        ])
        .cwd(&env.work)
        .env("BEAD_HOME", &env.home)
        .env("LOGNAME", "all")
        .env("USER", "---")
        .expect_json();
    assert_eq!(with_cursor["count"].as_i64(), Some(1), "{with_cursor:?}");
    assert!(cursor_path.exists());

    let wrong = sandbox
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
            "1s",
            "--as",
            "carol",
        ])
        .cwd(&env.work)
        .env("BEAD_HOME", &env.home)
        .run_json();
    assert_eq!(code(&wrong), "VALIDATION", "{wrong:?}");
}

#[test]
fn board_wait_startup_recovery_with_max_u64_interval_never_panics() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-wait-max-interval");
    let env = init_board(&root, "alpha", "alp");
    let beta_remote = root.join("beta.git");
    std::fs::create_dir_all(&beta_remote).unwrap();
    git(["init", "--bare"], Some(&beta_remote));
    run_cmd(
        &env.work,
        &env.home,
        &[
            "board",
            "init",
            "--remote",
            path_text(&beta_remote),
            "--alias",
            "beta",
            "--prefix",
            "bet",
        ],
    );
    post_msg(
        &env.work,
        &env.home,
        "alpha",
        "eng",
        "hello @georg",
        "alice",
    );

    // Corrupt beta's shared cursor so skip_seed_board records backoff with max u64 interval.
    let beta_dir = board_dir(&env.work, &env.home, "beta");
    let caller = BoardCaller::by_handle("georg").unwrap();
    let cursors = env
        .home
        .join(".boards")
        .join(&beta_dir)
        .join(layout::BOARD_CURSORS);
    std::fs::create_dir_all(&cursors).unwrap();
    std::fs::write(cursors.join(cursor_file_name(&caller)), b"{corrupt").unwrap();

    let batch = sandbox
        .cmd([
            "board",
            "wait",
            "--inbox",
            "--all-boards",
            "--local",
            "--interval",
            "18446744073709551615s",
            "--timeout",
            "5s",
            "--as",
            "georg",
        ])
        .cwd(&env.work)
        .env("BEAD_HOME", &env.home)
        .expect_json();
    assert_eq!(batch["count"].as_i64(), Some(1), "{batch:?}");
}
