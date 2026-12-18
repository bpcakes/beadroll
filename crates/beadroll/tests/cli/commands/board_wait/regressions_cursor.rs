use std::io::Read as _;
use std::path::Path;
use std::process::{ChildStdout, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use beadroll_test_support::{code, exited_within, git, parse_json, path_text, within};
use rustix::process::{Pid, Signal, kill_process};

use super::{init_board, post_msg, reply_msg, spawn_stderr_drain};

fn init_second_board(root: &Path, work: &Path, home: &Path, alias: &str, prefix: &str) {
    let remote = root.join(format!("{alias}.git"));
    std::fs::create_dir_all(&remote).unwrap();
    git(["init", "--bare"], Some(&remote));
    crate::sandbox()
        .cmd([
            "board",
            "init",
            "--remote",
            path_text(&remote),
            "--alias",
            alias,
            "--prefix",
            prefix,
        ])
        .cwd(work)
        .env("BEAD_HOME", home)
        .expect_json();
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

fn wait_channel_cmd(
    work: &Path,
    home: &Path,
    cursor_path: &Path,
    extra: &[&str],
) -> std::process::Command {
    let mut args = vec![
        "board",
        "wait",
        "--channel",
        "eng",
        "--all-boards",
        "--local",
        "--cursor-file",
        path_text(cursor_path),
        "--as",
        "georg",
    ];
    args.extend_from_slice(extra);
    crate::sandbox()
        .cmd(args)
        .cwd(work)
        .env("BEAD_HOME", home)
        .command()
}

#[test]
fn board_wait_cursor_file_saves_non_inbox_baseline_across_timeout_and_multi_board_epipe() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-wait-cursor-baseline");
    let env = init_board(&root, "alpha", "alp");
    init_second_board(&root, &env.work, &env.home, "beta", "bet");
    let cursor_path = root.join("chan-cursor.json");

    // Run 1 times out with zero events on `--channel eng` — must still persist starting baseline.
    post_msg(&env.work, &env.home, "alpha", "eng", "old-alpha", "alice");
    let empty = sandbox
        .cmd([
            "board",
            "wait",
            "--channel",
            "eng",
            "--all-boards",
            "--local",
            "--cursor-file",
            path_text(&cursor_path),
            "--interval",
            "50ms",
            "--timeout",
            "1500ms",
            "--as",
            "georg",
        ])
        .cwd(&env.work)
        .env("BEAD_HOME", &env.home)
        .run_json();
    assert_eq!(code(&empty), "TIMEOUT");
    assert!(cursor_path.exists(), "initial baseline must be persisted");

    // Post on BOTH boards while watcher is down; stream, flush ONLY board 1, then drop stdout (EPIPE).
    post_msg(&env.work, &env.home, "alpha", "eng", "new-alpha", "alice");
    post_msg(&env.work, &env.home, "beta", "eng", "new-beta", "bob");

    let mut child = wait_channel_cmd(
        &env.work,
        &env.home,
        &cursor_path,
        &["--stream", "--interval", "50ms", "--timeout", "10s"],
    )
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .spawn()
    .unwrap();
    let mut stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    let (err_tx, err_rx) = mpsc::channel();
    let _err_thread = spawn_stderr_drain(stderr, err_tx);

    let first = parse_json(&read_one_line(&mut stdout)).unwrap();
    let first_body = first["body"].as_str().unwrap().to_owned();
    assert!(
        first_body == "new-alpha" || first_body == "new-beta",
        "{first:?}"
    );
    drop(stdout);
    let status = exited_within(&mut child, Duration::from_secs(5)).expect("exit on EPIPE");
    let _ = err_rx.recv_timeout(Duration::from_secs(5));
    assert_eq!(status.code(), Some(0));

    // Restarting must deliver whichever board did NOT flush before EPIPE (never dropped!).
    let expected_second = if first_body == "new-alpha" {
        "new-beta"
    } else {
        "new-alpha"
    };
    let resumed_out = wait_channel_cmd(
        &env.work,
        &env.home,
        &cursor_path,
        &["--timeout", "5s", "--json"],
    )
    .output()
    .unwrap();
    assert!(resumed_out.status.success());
    let resumed = parse_json(&String::from_utf8(resumed_out.stdout).unwrap()).unwrap();
    let bodies: Vec<&str> = resumed["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["body"].as_str())
        .collect();
    assert!(
        bodies.contains(&expected_second),
        "unflushed peer board event must replay after EPIPE: {bodies:?}"
    );
}

#[test]
fn board_wait_cursor_file_delayed_same_board_writer_never_rolls_back_newer_progress() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-wait-cursor-no-rollback");
    let env = init_board(&root, "alpha", "alp");
    let cursor_path = root.join("same-board-cursor.json");

    let opened = post_msg(&env.work, &env.home, "alpha", "eng", "h1 @georg", "alice");
    let tid = opened["id"].as_str().unwrap().to_owned();

    // Writer A observes H1, delivers it to stdout, and pauses right before persisting its advance.
    let gate = root.join("persist-gate");
    let gate_ready = root.join("persist-gate.ready");
    let gate_go = root.join("persist-gate.go");
    let child_a = sandbox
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
            "10s",
            "--as",
            "georg",
            "--json",
        ])
        .cwd(&env.work)
        .env("BEAD_HOME", &env.home)
        .env(
            "BEAD_FAILPOINTS",
            format!(
                "wait.cursor.before-persist=pause-until({})",
                path_text(&gate)
            ),
        )
        .command()
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    within(Duration::from_secs(5), || gate_ready.exists());

    // Post descendant H2 and let Writer B deliver & persist BOTH H1 and H2 first.
    reply_msg(
        &env.work,
        &env.home,
        "alpha",
        &tid,
        "h2 descendant @georg",
        "alice",
    );
    let batch_b = sandbox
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
            "--as",
            "georg",
        ])
        .cwd(&env.work)
        .env("BEAD_HOME", &env.home)
        .expect_json();
    assert_eq!(batch_b["count"].as_i64(), Some(2), "{batch_b:?}");

    // Unpause delayed Writer A (which only knew H1); it must NOT roll back H2!
    std::fs::write(&gate_go, b"").unwrap();
    let out_a = child_a.wait_with_output().unwrap();
    assert!(
        out_a.status.success(),
        "writer A failed: {}",
        String::from_utf8_lossy(&out_a.stderr)
    );

    let after = sandbox
        .cmd([
            "board",
            "wait",
            "--inbox",
            "--board",
            "alpha",
            "--local",
            "--cursor-file",
            path_text(&cursor_path),
            "--interval",
            "50ms",
            "--timeout",
            "1s",
            "--as",
            "georg",
        ])
        .cwd(&env.work)
        .env("BEAD_HOME", &env.home)
        .run_json();
    assert_eq!(
        code(&after),
        "TIMEOUT",
        "delayed writer A must not roll back writer B's H2 coverage: {after:?}"
    );
}

#[test]
fn board_wait_cursor_file_persists_owned_replies_across_restart_for_retraction() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-wait-owned-restart");
    let env = init_board(&root, "alpha", "alp");
    let cursor_path = root.join("owned-cursor.json");

    let opened = post_msg(
        &env.work,
        &env.home,
        "alpha",
        "eng",
        "hello @georg",
        "alice",
    );
    let tid = opened["id"].as_str().unwrap().to_owned();

    // Run 1 delivers alice's post and tracks the thread.
    sandbox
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
            "--as",
            "georg",
        ])
        .cwd(&env.work)
        .env("BEAD_HOME", &env.home)
        .expect_json();

    // Caller posts own reply (silent in inbox) and alice posts a follow-up; run 2 observes both.
    let own = reply_msg(&env.work, &env.home, "alpha", &tid, "my answer", "georg");
    let own_id = own["id"].as_str().unwrap().to_owned();
    reply_msg(&env.work, &env.home, "alpha", &tid, "thanks", "alice");
    sandbox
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
            "--as",
            "georg",
        ])
        .cwd(&env.work)
        .env("BEAD_HOME", &env.home)
        .expect_json();

    // After restart, retracting the caller's own reply must emit `retract` in `--stream`.
    sandbox
        .cmd([
            "board", "retract", &own_id, "typo", "--board", "alpha", "--as", "georg",
        ])
        .cwd(&env.work)
        .env("BEAD_HOME", &env.home)
        .expect_json();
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
            "5s",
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
    let ev = parse_json(&read_one_line(&mut stdout)).unwrap();
    assert_eq!(ev["type"].as_str(), Some("retract"), "{ev:?}");
    assert_eq!(ev["id"].as_str(), Some(own_id.as_str()), "{ev:?}");
    let _ = kill_process(Pid::from_child(&child), Signal::INT);
    let _ = exited_within(&mut child, Duration::from_secs(5));
}

#[test]
fn board_wait_cursor_file_supports_per_board_handles_and_descriptive_filter_errors() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-wait-per-board-handles");
    let env = init_board(&root, "alpha", "alp");
    init_second_board(&root, &env.work, &env.home, "beta", "bet");
    let cursor_path = root.join("multi-handle-cursor.json");

    // Distinct per-board handles for the same human OS login.
    sandbox
        .cmd(["board", "config", "--board", "alpha", "--handle", "georg-a"])
        .cwd(&env.work)
        .env("BEAD_HOME", &env.home)
        .env("USER", "georg")
        .expect_json();
    sandbox
        .cmd(["board", "config", "--board", "beta", "--handle", "georg-b"])
        .cwd(&env.work)
        .env("BEAD_HOME", &env.home)
        .env("USER", "georg")
        .expect_json();
    post_msg(&env.work, &env.home, "alpha", "eng", "for alpha", "alice");

    // Run `--all-boards`, then narrow to `--board alpha` using the same cursor file!
    let all = sandbox
        .cmd([
            "board",
            "wait",
            "--channel",
            "eng",
            "--all-boards",
            "--local",
            "--cursor-file",
            path_text(&cursor_path),
            "--interval",
            "50ms",
            "--timeout",
            "1500ms",
        ])
        .cwd(&env.work)
        .env("BEAD_HOME", &env.home)
        .env("USER", "georg")
        .run_json();
    assert_eq!(code(&all), "TIMEOUT", "{all:?}");
    assert!(cursor_path.exists(), "initial baseline must be persisted");

    post_msg(
        &env.work,
        &env.home,
        "alpha",
        "eng",
        "second alpha",
        "alice",
    );
    let single = sandbox
        .cmd([
            "board",
            "wait",
            "--channel",
            "eng",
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
        .env("USER", "georg")
        .expect_json();
    assert_eq!(single["count"].as_i64(), Some(1), "{single:?}");

    // Mismatched channel filter error must include concrete channel names, not just `"channel"`.
    let mismatch = sandbox
        .cmd([
            "board",
            "wait",
            "--channel",
            "ops",
            "--board",
            "alpha",
            "--local",
            "--cursor-file",
            path_text(&cursor_path),
            "--timeout",
            "1s",
        ])
        .cwd(&env.work)
        .env("BEAD_HOME", &env.home)
        .env("USER", "georg")
        .run_json();
    assert_eq!(code(&mismatch), "VALIDATION");
    assert!(
        mismatch.stderr.contains("channel:eng") && mismatch.stderr.contains("channel:ops"),
        "filter mismatch must name both channels: {}",
        mismatch.stderr
    );
}
