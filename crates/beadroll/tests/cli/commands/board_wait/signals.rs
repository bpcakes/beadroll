mod delivery;

use std::fs::OpenOptions;
use std::io::Read as _;
use std::path::Path;
use std::process::{Child, ChildStdout, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use beadroll_test_support::{
    Json, code, exited_within, parse_json, path_text, shell_quoted, within,
};
use rustix::fs::{FlockOperation, flock};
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

struct ReapOnDrop(Option<Child>);

impl ReapOnDrop {
    fn new(child: Child) -> Self {
        Self(Some(child))
    }

    fn as_mut(&mut self) -> &mut Child {
        self.0.as_mut().expect("child still owned")
    }

    fn pid(&self) -> Pid {
        Pid::from_child(self.0.as_ref().expect("child still owned"))
    }
}

impl Drop for ReapOnDrop {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

#[test]
fn board_wait_stream_stalled_reader_exits_130_on_sigint_and_sigterm() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-wait-stalled-signal");
    let env = init_board(&root, "alpha", "alp");
    populate_large_backlog(&env.work, &env.home, 16, 50_000);

    for sig in [Signal::INT, Signal::TERM] {
        let mut raw_child = sandbox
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
        let mut stdout = raw_child.stdout.take().unwrap();
        let stderr = raw_child.stderr.take().unwrap();
        let mut child = ReapOnDrop::new(raw_child);
        let (err_tx, err_rx) = mpsc::channel();
        let _err_thread = spawn_stderr_drain(stderr, err_tx);

        // Read strictly line 1 so the child proceeds to flood stdout (>800 KiB) and stalls.
        let first = parse_json(&read_one_line_unbuffered(&mut stdout)).unwrap();
        assert_eq!(first["body"].as_str(), Some("msg-0-first"));

        // Confirm the kernel pipe buffer has accumulated unread bytes regardless of OS pipe size.
        within(Duration::from_secs(5), || {
            ioctl_fionread(&stdout).unwrap_or(0) >= 4_096
        });

        let pid = child.pid();
        kill_process(pid, sig).expect("send signal to stalled writer");

        let status = exited_within(child.as_mut(), Duration::from_secs(15))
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
            "1500ms",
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
    let status = exited_within(&mut child, Duration::from_secs(15))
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

    let status = exited_within(&mut child, Duration::from_secs(15))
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
        let status = exited_within(&mut child, Duration::from_secs(15))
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

#[test]
fn board_wait_cursor_file_honors_sigint_during_sibling_lock_wait_and_inode_home_guard() {
    let sandbox = crate::sandbox();
    let root = sandbox.root().join("board-wait-cursor-lock-cancel");
    let env = init_board(&root, "alpha", "alp");
    let cursor_path = root.join("locked-cursor.json");
    let lock_path = root.join(".locked-cursor.json.lock");

    // On case-insensitive filesystems (e.g. macOS APFS), case-varied BEAD_HOME must be rejected.
    let home_upper = Path::new(&env.home.to_string_lossy().to_uppercase()).join("case-cursor.json");
    if std::fs::metadata(home_upper.parent().unwrap()).is_ok() {
        let rejected = sandbox
            .cmd([
                "board",
                "wait",
                "--inbox",
                "--board",
                "alpha",
                "--local",
                "--cursor-file",
                path_text(&home_upper),
                "--timeout",
                "1s",
                "--as",
                "georg",
            ])
            .cwd(&env.work)
            .env("BEAD_HOME", &env.home)
            .run_json();
        assert_eq!(
            code(&rejected),
            "VALIDATION",
            "case-varied BEAD_HOME path must be rejected by inode check: {rejected:?}"
        );
    }

    // Flush line 1 in stream mode, pause right before persist, hold sibling lock, then SIGINT.
    post_msg(
        &env.work,
        &env.home,
        "alpha",
        "eng",
        "lock-test @georg",
        "alice",
    );
    let gate = root.join("lock-persist-gate");
    let gate_ready = root.join("lock-persist-gate.ready");
    let gate_go = root.join("lock-persist-gate.go");

    let mut raw_child = sandbox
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
            "30s",
            "--as",
            "georg",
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
    let mut stdout = raw_child.stdout.take().unwrap();
    let mut child = ReapOnDrop::new(raw_child);
    let first = parse_json(&read_one_line_unbuffered(&mut stdout)).unwrap();
    assert_eq!(first["body"].as_str(), Some("lock-test @georg"));
    within(Duration::from_secs(5), || gate_ready.exists());

    // Hold sibling lock externally before releasing persist_advances; SIGINT must exit 130 promptly.
    let lock_file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lock_path)
        .unwrap();
    flock(&lock_file, FlockOperation::LockExclusive).unwrap();
    std::fs::write(&gate_go, b"").unwrap();

    kill_process(child.pid(), Signal::INT).unwrap();
    let status = exited_within(child.as_mut(), Duration::from_secs(10))
        .expect("post-flush cursor lock wait must honor SIGINT promptly");
    let _ = flock(&lock_file, FlockOperation::Unlock);
    assert_eq!(status.code(), Some(130));
}
