use std::fs::File;
use std::io::Read as _;
use std::process::{Command, Stdio};
use std::time::Duration;

use beadroll_test_support::{Gate, Sandbox, exited_within, parse_json, path_text, wait_until};
use rustix::fs::{FlockOperation, OFlags, fcntl_getfl, fcntl_setfl, flock};
use rustix::io::{Errno, ioctl_fionread, write};
use rustix::process::{Signal, kill_process};

use super::super::BoardEnv;
use super::{ReapOnDrop, board_dir, init_board, populate_large_backlog, post_msg};

fn board_args(command: &str) -> [&str; 7] {
    [
        "board", command, "--board", "alpha", "--local", "--as", "georg",
    ]
}

fn board_command(sandbox: &Sandbox, env: &BoardEnv, command: &str) -> Command {
    sandbox
        .cmd(board_args(command))
        .cwd(&env.work)
        .env("BEAD_HOME", &env.home)
        .command()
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

#[test]
fn batch_timeout_or_closed_pipe_preserves_undelivered_cursor() {
    let sandbox = crate::sandbox();
    let env = init_board(&sandbox.root().join("batch-timeout"), "alpha", "alp");
    populate_large_backlog(&env.work, &env.home, 8, 50_000);
    let cursor = sandbox.root().join("batch.json");
    let mut cmd = board_command(&sandbox, &env, "wait");
    cmd.args([
        "--json",
        "--inbox",
        "--cursor-file",
        path_text(&cursor),
        "--timeout",
        "1500ms",
    ]);
    let mut child = start_writing(&mut cmd);
    let status = exited_within(child.as_mut(), Duration::from_secs(6))
        .expect("stalled batch stdout must time out");
    let mut stderr = String::new();
    child
        .as_mut()
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();
    assert_eq!(status.code(), Some(1), "{stderr}");
    assert_eq!(
        parse_json(stderr.trim()).unwrap()["error"]["code"].as_str(),
        Some("TIMEOUT")
    );

    let mut child = start_writing(&mut cmd);
    drop(child.as_mut().stdout.take());
    let status = exited_within(child.as_mut(), Duration::from_secs(6)).unwrap();
    assert_eq!(status.code(), Some(0));

    let resumed = cmd.output().unwrap();
    assert!(
        resumed.status.success(),
        "{}",
        String::from_utf8_lossy(&resumed.stderr)
    );
    let doc = parse_json(std::str::from_utf8(&resumed.stdout).unwrap()).unwrap();
    assert_eq!(doc["events"].as_array().unwrap().len(), 9);
}

#[test]
fn structured_wait_and_read_honor_signals_on_stalled_stdout() {
    let sandbox = crate::sandbox();
    let env = init_board(&sandbox.root().join("batch-signals"), "alpha", "alp");
    populate_large_backlog(&env.work, &env.home, 8, 50_000);
    for command in ["wait", "read"] {
        for format in [None, Some("--json")] {
            let mut cmd = board_command(&sandbox, &env, command);
            cmd.args(format);
            if command == "wait" {
                cmd.args(["--inbox", "--timeout", "inf"]);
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

#[test]
fn batch_cancellation_after_flush_is_observed_during_cursor_commit() {
    let sandbox = crate::sandbox();
    let env = init_board(&sandbox.root().join("batch-delivery"), "alpha", "alp");
    post_msg(
        &env.work,
        &env.home,
        "alpha",
        "eng",
        "still unread",
        "alice",
    );
    let cursor = sandbox.root().join("batch.json");
    let gate = Gate::new(&sandbox, "persist");
    let mut cmd = crate::this_build(&sandbox, "delivery")
        .cmd(board_args("wait"))
        .cwd(&env.work)
        .env("BEAD_HOME", &env.home)
        .failpoints(&gate.at("wait.cursor.before-persist"))
        .command();
    cmd.args([
        "--json",
        "--inbox",
        "--cursor-file",
        path_text(&cursor),
        "--timeout",
        "8s",
    ]);
    let mut child = start_writing(&mut cmd);
    wait_until("cursor persistence", Duration::from_secs(5), || {
        gate.ready().exists()
    });
    let lock = File::open(sandbox.root().join(".batch.json.lock")).unwrap();
    flock(&lock, FlockOperation::NonBlockingLockExclusive).unwrap();
    kill_process(child.pid(), Signal::TERM).unwrap();
    gate.open();
    let status = exited_within(child.as_mut(), Duration::from_secs(6)).unwrap();
    assert_eq!(status.code(), Some(130));
    drop(lock);
    cmd.env_remove("BEAD_FAILPOINTS");
    let run = cmd.output().unwrap();
    assert!(run.status.success());
    let doc = parse_json(std::str::from_utf8(&run.stdout).unwrap()).unwrap();
    assert_eq!(doc["events"].as_array().unwrap().len(), 1);
}

#[test]
fn inbox_cancellation_after_flush_interrupts_workspace_lock_wait() {
    let sandbox = crate::sandbox();
    let env = init_board(&sandbox.root().join("inbox-delivery"), "alpha", "alp");
    post_msg(
        &env.work,
        &env.home,
        "alpha",
        "eng",
        "still unread",
        "alice",
    );
    let dir = board_dir(&env.work, &env.home, "alpha");
    let lock = File::open(env.home.join(".boards").join(dir).join("lock")).unwrap();
    flock(&lock, FlockOperation::NonBlockingLockExclusive).unwrap();
    let mut cmd = board_command(&sandbox, &env, "inbox");
    cmd.arg("--json");
    let mut child = start_writing(&mut cmd);
    kill_process(child.pid(), Signal::TERM).unwrap();
    let status = exited_within(child.as_mut(), Duration::from_secs(6)).unwrap();
    assert_eq!(status.code(), Some(130));
    drop(lock);
    let run = cmd.output().unwrap();
    assert!(run.status.success());
    let doc = parse_json(std::str::from_utf8(&run.stdout).unwrap()).unwrap();
    assert_eq!(doc["delivered"].as_i64(), Some(1));
}

#[test]
fn wait_timeout_exits_even_when_stderr_is_full() {
    let sandbox = crate::sandbox();
    let env = init_board(&sandbox.root().join("full-stderr"), "alpha", "alp");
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
    let mut cmd = board_command(&sandbox, &env, "wait");
    cmd.args(["--stream", "--timeout", "250ms"])
        .stderr(Stdio::from(writer));
    let mut child = ReapOnDrop::new(cmd.spawn().unwrap());
    let status = exited_within(child.as_mut(), Duration::from_secs(5))
        .expect("timeout reporting must not block");
    assert_eq!(status.code(), Some(1));
}
