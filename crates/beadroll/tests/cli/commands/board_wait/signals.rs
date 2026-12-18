use std::io::Read as _;
use std::process::{ChildStdout, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use beadroll_test_support::{Json, exited_within, parse_json, path_text, shell_quoted, within};
use rustix::io::ioctl_fionread;
use rustix::process::{Pid, Signal, kill_process};

use super::{
    board_dir, fake_git_exec_dir, init_board, pid_alive, post_msg, spawn_stderr_drain,
    wait_pid_log_nonempty,
};

fn read_one_line_unbuffered(stdout: &mut ChildStdout) -> String {
    let mut bytes = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        let n = stdout.read(&mut byte).expect("read stdout byte");
        assert!(n > 0, "unexpected EOF before first NDJSON line");
        if byte[0] == b'\n' {
            break;
        }
        bytes.push(byte[0]);
    }
    String::from_utf8(bytes).expect("UTF-8 NDJSON line")
}

fn populate_large_backlog(
    work: &std::path::Path,
    home: &std::path::Path,
    count: usize,
    size: usize,
) {
    post_msg(work, home, "alpha", "eng", "msg-0-first", "alice");
    for idx in 1..=count {
        let mut body = format!("msg-{idx}-");
        body.push_str(&"x".repeat(size));
        post_msg(work, home, "alpha", "eng", &body, "alice");
    }
}

#[test]
fn board_wait_stream_stalled_reader_exits_130_on_sigint_and_sigterm() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-wait-stalled-signal");
    let env = init_board(&root, "alpha", "alp");
    populate_large_backlog(&env.work, &env.home, 8, 50_000);

    for sig in [Signal::INT, Signal::TERM] {
        let mut child = sandbox
            .cmd([
                "board",
                "wait",
                "--inbox",
                "--board",
                "alpha",
                "--local",
                "--stream",
                "--timeout",
                "inf",
                "--interval",
                "50ms",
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

        // Read strictly line 1 so the child proceeds to flood stdout with >400 KiB and stalls.
        let first = parse_json(&read_one_line_unbuffered(&mut stdout)).unwrap();
        assert_eq!(first["body"].as_str(), Some("msg-0-first"));

        // Confirm the kernel pipe buffer has accumulated unread bytes from the stalled writer.
        within(Duration::from_secs(5), || {
            ioctl_fionread(&stdout).unwrap_or(0) >= 16_384
        });

        let pid = Pid::from_child(&child);
        kill_process(pid, sig).expect("send signal to stalled writer");

        let status = exited_within(&mut child, Duration::from_secs(5))
            .unwrap_or_else(|| panic!("stalled stream did not exit promptly on {sig:?}"));
        let stderr_text = err_rx
            .recv_timeout(Duration::from_secs(5))
            .unwrap_or_default();
        assert_eq!(
            status.code(),
            Some(130),
            "expected exit 130 on {sig:?}; stderr={stderr_text}"
        );
    }
}

#[test]
fn board_wait_stream_stalled_reader_exits_1_with_timeout_code_on_finite_timeout() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-wait-stalled-timeout");
    let env = init_board(&root, "alpha", "alp");
    populate_large_backlog(&env.work, &env.home, 8, 50_000);

    let mut child = sandbox
        .cmd([
            "board",
            "wait",
            "--inbox",
            "--board",
            "alpha",
            "--local",
            "--stream",
            "--timeout",
            "500ms",
            "--interval",
            "50ms",
            "--as",
            "georg",
            "--json",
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

    let first = parse_json(&read_one_line_unbuffered(&mut stdout)).unwrap();
    assert_eq!(first["body"].as_str(), Some("msg-0-first"));

    // Do NOT drain stdout further; finite `--timeout` must cancel the blocked write cleanly.
    let status = exited_within(&mut child, Duration::from_secs(5))
        .expect("stalled stream did not time out promptly");
    let stderr_text = err_rx
        .recv_timeout(Duration::from_secs(5))
        .unwrap_or_default();
    assert_eq!(status.code(), Some(1), "stderr={stderr_text}");
    let err_doc: Json = parse_json(stderr_text.trim())
        .unwrap_or_else(|e| panic!("expected JSON error on stderr ({e}): {stderr_text:?}"));
    assert_eq!(
        err_doc["error"]["code"].as_str(),
        Some("TIMEOUT"),
        "{err_doc:?}"
    );
}

#[test]
fn board_wait_epipe_exits_zero_without_advancing_cursor_file_past_unflushed_events() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-wait-epipe");
    let env = init_board(&root, "alpha", "alp");
    populate_large_backlog(&env.work, &env.home, 6, 55_000);
    let cursor_path = root.join("wait-cursor.json");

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
            "--timeout",
            "10s",
            "--interval",
            "50ms",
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

    // Read only the first event, then close stdout to trigger EPIPE while ~330 KiB remains.
    let first = parse_json(&read_one_line_unbuffered(&mut stdout)).unwrap();
    assert_eq!(first["body"].as_str(), Some("msg-0-first"));
    drop(stdout);

    let status = exited_within(&mut child, Duration::from_secs(5))
        .expect("board wait did not exit cleanly after EPIPE");
    let stderr_text = err_rx
        .recv_timeout(Duration::from_secs(5))
        .unwrap_or_default();
    assert_eq!(
        status.code(),
        Some(0),
        "EPIPE must exit 0 cleanly; stderr={stderr_text}"
    );

    // Wait for cursor-file to be present and resume with the same `--cursor-file`.
    assert!(
        cursor_path.exists(),
        "flushed first item must persist cursor"
    );
    let rest = sandbox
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
    let prefixes: Vec<String> = rest["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["body"].as_str())
        .map(|b| b.split('-').take(2).collect::<Vec<_>>().join("-"))
        .collect();
    assert!(
        !prefixes.iter().any(|p| p == "msg-0"),
        "already-flushed msg-0 must not replay: {prefixes:?}"
    );
    assert!(
        prefixes.last().map(String::as_str) == Some("msg-6"),
        "unflushed tail up to msg-6 must replay after EPIPE: {prefixes:?}"
    );
    // Verify contiguous suffix with no dropped events between flushed and unflushed boundary.
    let nums: Vec<usize> = prefixes
        .iter()
        .map(|p| p.strip_prefix("msg-").unwrap().parse().unwrap())
        .collect();
    for pair in nums.windows(2) {
        assert_eq!(
            pair[1],
            pair[0] + 1,
            "replayed events must form contiguous suffix: {nums:?}"
        );
    }
}

#[test]
fn board_wait_sigint_and_sigterm_reap_detached_git_fetch_process_group_and_exit_130() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-wait-git-reap");
    let env = init_board(&root, "alpha", "alp");
    let dir = board_dir(&env.work, &env.home, "alpha");
    let meta_path = env.home.join(".boards").join(&dir).join("meta.json");

    for (idx, sig) in [Signal::INT, Signal::TERM].into_iter().enumerate() {
        let log = root.join(format!("helper-pids-{idx}"));
        std::fs::write(&log, "").unwrap();
        let fake_exec = root.join(format!("git-exec-{idx}"));
        fake_git_exec_dir(
            &fake_exec,
            &format!("echo $$ >> {}\nsleep 30", shell_quoted(&log)),
        );
        if meta_path.exists() {
            std::fs::remove_file(&meta_path).unwrap();
        }

        let mut child = sandbox
            .cmd([
                "board",
                "wait",
                "--inbox",
                "--board",
                "alpha",
                "--stream",
                "--timeout",
                "inf",
                "--interval",
                "100ms",
                "--as",
                "georg",
            ])
            .cwd(&env.work)
            .env("BEAD_HOME", &env.home)
            .env("GIT_EXEC_PATH", &fake_exec)
            .command()
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let stderr = child.stderr.take().unwrap();
        let (err_tx, err_rx) = mpsc::channel();
        let _err_thread = spawn_stderr_drain(stderr, err_tx);

        let pids = wait_pid_log_nonempty(&log, Duration::from_secs(10));
        assert!(!pids.is_empty(), "git helper must have started");

        kill_process(Pid::from_child(&child), sig).expect("send signal during fetch");
        let status = exited_within(&mut child, Duration::from_secs(5))
            .unwrap_or_else(|| panic!("wait did not exit promptly on {sig:?}"));
        let stderr_text = err_rx
            .recv_timeout(Duration::from_secs(5))
            .unwrap_or_default();
        assert_eq!(
            status.code(),
            Some(130),
            "expected exit 130 on {sig:?}; stderr={stderr_text}"
        );

        within(Duration::from_secs(10), || {
            !pids.iter().any(|pid| pid_alive(*pid))
        });
        let survivors: Vec<i32> = pids.into_iter().filter(|pid| pid_alive(*pid)).collect();
        for pid in &survivors {
            if let Some(p) = Pid::from_raw(*pid) {
                let _ = kill_process(p, Signal::KILL);
            }
        }
        assert_eq!(
            survivors,
            Vec::<i32>::new(),
            "detached git helper survived {sig:?}"
        );
    }
}
