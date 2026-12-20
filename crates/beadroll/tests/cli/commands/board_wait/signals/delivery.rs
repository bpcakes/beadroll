use std::fs::File;
use std::io::{BufRead as _, BufReader, Read as _};
use std::os::unix::fs::OpenOptionsExt as _;
use std::process::{Command, Stdio};
use std::time::Duration;

use beadroll_test_support::{Gate, Sandbox, exited_within, parse_json, path_text, wait_until};
use rustix::fs::{FlockOperation, OFlags, fcntl_getfl, fcntl_setfl, flock};
use rustix::io::{Errno, ioctl_fionread, write};
use rustix::process::{Signal, kill_process};

use super::super::{BoardEnv, ReapOnDrop};
use super::{init_board, populate_large_backlog};
use crate::commands::fixtures::make_pty_pair;

fn board_args(command: &str) -> [&str; 7] {
    [
        "board", command, "--board", "alpha", "--local", "--as", "georg",
    ]
}

fn board_command(env: &BoardEnv<'_>, command: &str) -> Command {
    env.cmd(board_args(command)).command()
}

fn start_writing(cmd: &mut Command) -> ReapOnDrop {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = ReapOnDrop::new(cmd.spawn().unwrap());
    let stdout = child.as_mut().stdout.as_ref().unwrap();
    wait_until("board stdout", Duration::from_secs(10), || {
        ioctl_fionread(stdout).unwrap_or(0) > 0
    });
    child
}

fn assert_batch_timeout(mut child: ReapOnDrop) {
    let status = exited_within(child.as_mut(), Duration::from_secs(6))
        .expect("stalled batch delivery must time out");
    let mut stderr = String::new();
    child
        .as_mut()
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();
    assert_eq!(status.code(), Some(1), "{stderr}");
    let error = &parse_json(stderr.trim()).unwrap()["error"];
    assert_eq!(error["code"].as_str(), Some("TIMEOUT"));
    assert_ne!(error["details"]["reason"].as_str(), Some("wait_timeout"));
}

#[test]
fn batch_timeout_or_closed_pipe_preserves_undelivered_cursor() {
    let sandbox = crate::sandbox();
    let env = init_board(
        &sandbox,
        &sandbox.root().join("batch-timeout"),
        "alpha",
        "alp",
    );
    populate_large_backlog(&env, 8, 50_000);
    let cursor = sandbox.root().join("batch.json");
    let mut cmd = board_command(&env, "wait");
    cmd.args([
        "--json",
        "--inbox",
        "--cursor-file",
        path_text(&cursor),
        "--timeout",
        "1500ms",
    ]);
    let child = start_writing(&mut cmd);
    assert_batch_timeout(child);

    let mut child = start_writing(&mut cmd);
    drop(child.as_mut().stdout.take());
    let status = exited_within(child.as_mut(), Duration::from_secs(6)).unwrap();
    assert_eq!(status.code(), Some(0));

    assert_eq!(resume(cmd)["events"].as_array().unwrap().len(), 9);
}

#[test]
fn structured_wait_and_read_honor_signals_on_stalled_stdout() {
    let sandbox = crate::sandbox();
    let env = init_board(
        &sandbox,
        &sandbox.root().join("batch-signals"),
        "alpha",
        "alp",
    );
    // A thread includes full bodies even when list previews fit in the pipe.
    let body = "x".repeat(50_000);
    let root = env.post_msg("alpha", "eng", &body, "alice");
    let thread = root["id"].as_str().unwrap();
    for _ in 0..8 {
        env.reply_msg("alpha", thread, &body, "alice");
    }
    for command in ["wait", "read"] {
        for format in [None, Some("--json")] {
            let mut cmd = board_command(&env, command);
            cmd.args(format);
            if command == "wait" {
                cmd.args(["--inbox", "--timeout", "inf"]);
            } else {
                cmd.args(["--thread", thread]);
            }
            for signal in [Signal::TERM, Signal::INT] {
                let mut child = start_writing(&mut cmd);
                kill_process(child.pid(), signal).unwrap();
                let status = exited_within(child.as_mut(), Duration::from_secs(6)).unwrap();
                assert_eq!(
                    status.code(),
                    Some(130),
                    "{command} {format:?} on {signal:?}"
                );
            }
        }
    }
}

fn batch_on_terminal(env: &BoardEnv<'_>, timeout: &str) -> (ReapOnDrop, File) {
    let (master, path) = make_pty_pair();
    let slave = File::options()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOCTTY)
        .open(path)
        .unwrap();
    let child = board_command(env, "wait")
        .args(["--json", "--inbox", "--timeout", timeout])
        .stdin(Stdio::null())
        .stdout(slave)
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    (ReapOnDrop::new(child), File::from(master))
}

#[test]
fn wait_delivers_a_large_batch_to_a_draining_terminal_and_interrupts_a_stalled_one() {
    let sandbox = crate::sandbox();
    let env = init_board(&sandbox, &sandbox.root().join("batch-tty"), "alpha", "alp");
    populate_large_backlog(&env, 8, 50_000);
    let (mut child, terminal) = batch_on_terminal(&env, "3s");
    let reader = std::thread::spawn(move || {
        let mut line = String::new();
        BufReader::new(terminal).read_line(&mut line).unwrap();
        line
    });
    let status = exited_within(child.as_mut(), Duration::from_secs(8)).unwrap();
    assert!(status.success(), "{status}");
    let line = reader.join().unwrap();
    assert!(line.len() > 400_000);
    assert_eq!(parse_json(line.trim()).unwrap()["count"].as_i64(), Some(9));

    let (mut child, mut terminal) = batch_on_terminal(&env, "inf");
    let flags = fcntl_getfl(&terminal).unwrap();
    fcntl_setfl(&terminal, flags | OFlags::NONBLOCK).unwrap();
    wait_until("terminal output", Duration::from_secs(6), || {
        matches!(terminal.read(&mut [0]), Ok(1))
    });
    kill_process(child.pid(), Signal::TERM).unwrap();
    let status = exited_within(child.as_mut(), Duration::from_secs(6)).unwrap();
    assert_eq!(status.code(), Some(130));

    let (child, _stalled_terminal) = batch_on_terminal(&env, "1500ms");
    assert_batch_timeout(child);
}

fn paused_delivery(
    sandbox: &Sandbox,
    command: &str,
    point: &str,
    extra_args: &[&str],
) -> (Command, ReapOnDrop, Gate) {
    let env = init_board(sandbox, &sandbox.root().join("delivery"), "alpha", "alp");
    env.post_msg("alpha", "eng", "still unread", "alice");
    let gate = Gate::new(sandbox, "persist");
    let mut cmd = env
        .cli
        .machine_cmd(&crate::this_build(sandbox, "delivery"), board_args(command))
        .failpoints(&gate.at(point))
        .command();
    cmd.arg("--json").args(extra_args);
    let child = start_writing(&mut cmd);
    wait_until("cursor persistence", Duration::from_secs(5), || {
        gate.ready().exists()
    });
    (cmd, child, gate)
}

fn paused_batch(sandbox: &Sandbox, point: &str, timeout: &str) -> (Command, ReapOnDrop, Gate) {
    let cursor = sandbox.root().join("batch.json");
    paused_delivery(
        sandbox,
        "wait",
        point,
        &[
            "--inbox",
            "--cursor-file",
            path_text(&cursor),
            "--timeout",
            timeout,
        ],
    )
}

fn interrupt_delivery(mut child: ReapOnDrop, gate: Gate) {
    kill_process(child.pid(), Signal::TERM).unwrap();
    gate.open();
    let status = exited_within(child.as_mut(), Duration::from_secs(6)).unwrap();
    assert_eq!(status.code(), Some(130));
}

fn resume(mut cmd: Command) -> beadroll_test_support::Json {
    cmd.env_remove("BEAD_FAILPOINTS");
    let run = cmd.output().unwrap();
    assert!(
        run.status.success(),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    parse_json(std::str::from_utf8(&run.stdout).unwrap()).unwrap()
}

#[test]
fn batch_cancellation_after_flush_is_observed_during_cursor_commit() {
    let sandbox = crate::sandbox();
    let (cmd, child, gate) = paused_batch(&sandbox, "wait.cursor.before-persist", "8s");
    let lock = File::open(sandbox.root().join(".batch.json.lock")).unwrap();
    flock(&lock, FlockOperation::NonBlockingLockExclusive).unwrap();
    interrupt_delivery(child, gate);
    drop(lock);
    assert_eq!(resume(cmd)["events"].as_array().unwrap().len(), 1);
}

// The first rename seeds the baseline. The second acknowledges the flushed batch.
const BATCH_RENAME: &str = "wait.cursor.before-rename@nth(2)";

#[test]
fn batch_cancellation_before_cursor_rename_preserves_the_prior_cursor() {
    let sandbox = crate::sandbox();
    let (cmd, child, gate) = paused_batch(&sandbox, BATCH_RENAME, "8s");
    let cursor = sandbox.root().join("batch.json");
    let prior = std::fs::read(&cursor).unwrap();
    interrupt_delivery(child, gate);
    assert_eq!(std::fs::read(&cursor).unwrap(), prior);
    assert_eq!(resume(cmd)["events"].as_array().unwrap().len(), 1);
}

#[test]
fn batch_deadline_before_cursor_rename_preserves_the_prior_cursor() {
    let sandbox = crate::sandbox();
    let (cmd, mut child, gate) = paused_batch(&sandbox, BATCH_RENAME, "1500ms");
    let cursor = sandbox.root().join("batch.json");
    let prior = std::fs::read(&cursor).unwrap();
    assert!(exited_within(child.as_mut(), Duration::from_millis(1500)).is_none());
    gate.open();
    assert_batch_timeout(child);
    assert_eq!(std::fs::read(&cursor).unwrap(), prior);
    assert_eq!(resume(cmd)["events"].as_array().unwrap().len(), 1);
}

#[test]
fn batch_deadline_after_cursor_rename_keeps_the_successful_delivery() {
    let sandbox = crate::sandbox();
    let (_, mut child, gate) = paused_batch(&sandbox, "wait.cursor.after-rename@nth(2)", "1500ms");
    assert!(exited_within(child.as_mut(), Duration::from_millis(1500)).is_none());
    gate.open();
    let status = exited_within(child.as_mut(), Duration::from_secs(6)).unwrap();
    assert!(status.success(), "{status}");
}

#[test]
fn inbox_cancellation_after_cursor_rename_keeps_the_delivered_cursor() {
    let sandbox = crate::sandbox();
    let (cmd, child, gate) = paused_delivery(&sandbox, "inbox", "atomic-written:/cursors/", &[]);
    interrupt_delivery(child, gate);
    assert_eq!(resume(cmd)["delivered"].as_i64(), Some(0));
}

#[test]
fn inbox_cancellation_after_flush_interrupts_workspace_lock_wait() {
    let sandbox = crate::sandbox();
    let env = init_board(
        &sandbox,
        &sandbox.root().join("inbox-delivery"),
        "alpha",
        "alp",
    );
    env.post_msg("alpha", "eng", "still unread", "alice");
    let lock = File::open(env.board_dir("alpha").join("lock")).unwrap();
    flock(&lock, FlockOperation::NonBlockingLockExclusive).unwrap();
    let mut cmd = board_command(&env, "inbox");
    cmd.arg("--json");
    let mut child = start_writing(&mut cmd);
    kill_process(child.pid(), Signal::TERM).unwrap();
    let status = exited_within(child.as_mut(), Duration::from_secs(6)).unwrap();
    assert_eq!(status.code(), Some(130));
    drop(lock);
    assert_eq!(resume(cmd)["delivered"].as_i64(), Some(1));
}

#[test]
fn wait_timeout_exits_even_when_stderr_is_full() {
    let sandbox = crate::sandbox();
    let env = init_board(
        &sandbox,
        &sandbox.root().join("full-stderr"),
        "alpha",
        "alp",
    );
    let (_reader, writer) = rustix::pipe::pipe().unwrap();
    let flags = fcntl_getfl(&writer).unwrap();
    fcntl_setfl(&writer, flags | OFlags::NONBLOCK).unwrap();
    for size in [4096, 1] {
        let block = vec![b'x'; size];
        loop {
            match write(&writer, &block) {
                Ok(_) | Err(Errno::INTR) => {}
                Err(Errno::AGAIN) => break,
                Err(err) => panic!("fill stderr pipe: {err}"),
            }
        }
    }
    fcntl_setfl(&writer, flags).unwrap();
    let mut cmd = board_command(&env, "wait");
    cmd.args(["--stream", "--timeout", "250ms"])
        .stderr(Stdio::from(writer));
    let mut child = ReapOnDrop::new(cmd.spawn().unwrap());
    let status = exited_within(child.as_mut(), Duration::from_secs(5))
        .expect("timeout reporting must not block");
    assert_eq!(status.code(), Some(1));
}
