mod basics;
mod cursor_file;
mod hardening;
mod regressions_after;
mod regressions_cursor;
mod regressions_frontiers;
mod regressions_inbox;
mod regressions_monotonic;
mod regressions_multi;
mod regressions_recovery;
mod signals;
mod stream;

use std::ffi::OsStr;
use std::io::{BufRead as _, BufReader, Read as _};
use std::path::{Path, PathBuf};
use std::process::{ChildStdout, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use beadroll_test_support::{
    Gate, Invocation, Json, Sandbox, SandboxInvocation, exited_within, git, parse_json, path_text,
    shell_quoted, timed_script, wait_until,
};
use rustix::process::{Pid, Signal, kill_process, test_kill_process};

use super::board_fixture::{ReapOnDrop, board_dir, init_named_board};

pub(super) struct BoardEnv<'s> {
    sandbox: &'s Sandbox,
    pub(super) work: PathBuf,
    pub(super) home: PathBuf,
    pub(super) remote: PathBuf,
}

pub(super) fn init_board<'s>(
    sandbox: &'s Sandbox,
    root: &Path,
    alias: &str,
    prefix: &str,
) -> BoardEnv<'s> {
    let work = root.join("work");
    let home = root.join("home");
    std::fs::create_dir_all(&work).unwrap();
    let remote = init_named_board(sandbox, root, &work, &home, alias, alias, prefix);
    BoardEnv {
        sandbox,
        work,
        home,
        remote,
    }
}

fn join_board<'s>(
    sandbox: &'s Sandbox,
    remote: &Path,
    work: PathBuf,
    home: PathBuf,
    alias: &str,
) -> BoardEnv<'s> {
    std::fs::create_dir_all(&work).unwrap();
    let env = BoardEnv {
        sandbox,
        work,
        home,
        remote: remote.to_path_buf(),
    };
    env.run_cmd(&["board", "join", path_text(remote), "--alias", alias]);
    env
}

impl BoardEnv<'_> {
    fn init_peer(&self, root: &Path, alias: &str, prefix: &str) -> PathBuf {
        init_named_board(
            self.sandbox,
            root,
            &self.work,
            &self.home,
            alias,
            alias,
            prefix,
        )
    }

    pub(super) fn cmd(
        &self,
        args: impl IntoIterator<Item = impl AsRef<OsStr>>,
    ) -> SandboxInvocation<'_> {
        self.sandbox
            .cmd(args)
            .cwd(&self.work)
            .env("BEAD_HOME", &self.home)
    }

    pub(super) fn run_cmd(&self, args: &[&str]) -> Json {
        self.cmd(args).expect_json()
    }

    pub(super) fn board_dir(&self, alias: &str) -> String {
        board_dir(self.sandbox, &self.work, &self.home, alias)
    }

    pub(super) fn post_msg(&self, alias: &str, channel: &str, body: &str, handle: &str) -> Json {
        self.run_cmd(&[
            "board", "post", channel, body, "--board", alias, "--as", handle,
        ])
    }

    pub(super) fn reply_msg(&self, alias: &str, thread_id: &str, body: &str, handle: &str) -> Json {
        self.run_cmd(&[
            "board", "reply", thread_id, body, "--board", alias, "--as", handle,
        ])
    }
}

fn inbox_wait<'a>(
    alias: &'a str,
    caller: &'a str,
    options: impl IntoIterator<Item = &'a str>,
) -> impl Iterator<Item = &'a str> {
    ["board", "wait", "--inbox", "--board", alias]
        .into_iter()
        .chain(options)
        .chain(["--as", caller])
}

fn local_cursor_wait<'a>(
    alias: &'a str,
    caller: &'a str,
    cursor: &'a Path,
    timeout: &'a str,
) -> impl Iterator<Item = &'a str> {
    inbox_wait(
        alias,
        caller,
        [
            "--local",
            "--cursor-file",
            path_text(cursor),
            "--timeout",
            timeout,
        ],
    )
}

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

fn interrupt_after_first_line(command: Invocation<'_>, cursor: &Path) -> Json {
    let gate = Gate::from_path(cursor.with_extension("gate"));
    let cmd = command
        .failpoints(&gate.at("wait.cursor.before-persist"))
        .command();
    let (mut child, stdout, stderr) = spawn_raw_stream(cmd);
    wait_until("first cursor advance", Duration::from_secs(5), || {
        gate.ready().exists()
    });

    // Read exactly what was flushed and close the pipe before the next write.
    let available = rustix::io::ioctl_fionread(&stdout).unwrap();
    let mut line = String::new();
    stdout.take(available).read_to_string(&mut line).unwrap();
    gate.open();

    let status = exited_within(child.as_mut(), Duration::from_secs(10)).expect("exit on EPIPE");
    let stderr = stderr.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(status.code(), Some(0), "{stderr}");
    assert!(line.ends_with('\n'), "missing complete event {line:?}");
    parse_json(&line).unwrap()
}

pub(super) struct StreamChild {
    child: ReapOnDrop,
    lines: Receiver<String>,
    stderr: Receiver<String>,
    _out_thread: JoinHandle<()>,
}

impl StreamChild {
    pub(super) fn spawn(cmd: Command) -> Self {
        let (child, stdout, stderr) = spawn_raw_stream(cmd);
        let (out_tx, lines) = mpsc::channel();
        let out_thread = std::thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            let mut buf = String::new();
            while reader.read_line(&mut buf).unwrap_or(0) > 0 {
                let line = buf.trim_end_matches(['\r', '\n']).to_owned();
                buf.clear();
                if out_tx.send(line).is_err() {
                    break;
                }
            }
        });
        Self {
            child,
            lines,
            stderr,
            _out_thread: out_thread,
        }
    }

    pub(super) fn next_json(&self, timeout: Duration) -> Json {
        let line = self
            .lines
            .recv_timeout(timeout)
            .unwrap_or_else(|err| panic!("expected NDJSON line within {timeout:?}: {err}"));
        parse_json(&line).unwrap_or_else(|err| panic!("invalid NDJSON line {line:?}: {err}"))
    }

    pub(super) fn next_matching(&self, timeout: Duration, pred: impl Fn(&Json) -> bool) -> Json {
        let deadline = Instant::now() + timeout;
        let mut seen = Vec::new();
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(
                !remaining.is_zero(),
                "no matching NDJSON event within {timeout:?}; saw: {seen:?}"
            );
            let ev = self.next_json(remaining);
            if pred(&ev) {
                return ev;
            }
            seen.push(ev);
        }
    }

    pub(super) fn send_signal(&self, sig: Signal) {
        kill_process(self.child.pid(), sig).expect("deliver signal to board wait");
    }

    pub(super) fn wait_exit(mut self, timeout: Duration) -> (ExitStatus, String) {
        let status = exited_within(self.child.as_mut(), timeout)
            .unwrap_or_else(|| panic!("board wait did not exit within {timeout:?}"));
        let stderr = self
            .stderr
            .recv_timeout(Duration::from_secs(5))
            .unwrap_or_default();
        (status, stderr)
    }
}

fn spawn_raw_stream(mut cmd: Command) -> (ReapOnDrop, ChildStdout, Receiver<String>) {
    let child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn board wait");
    let mut child = ReapOnDrop::new(child);
    let stdout = child.as_mut().stdout.take().expect("piped stdout");
    let mut stderr = child.as_mut().stderr.take().expect("piped stderr");
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = String::new();
        let _ = stderr.read_to_string(&mut buf);
        let _ = tx.send(buf);
    });
    (child, stdout, rx)
}

pub(super) fn fake_git_exec_dir(dir: &Path, upload_pack_body: &str) {
    let exec_path = PathBuf::from(git(["--exec-path"], None).trim());
    std::fs::create_dir_all(dir).unwrap();
    for entry in std::fs::read_dir(&exec_path).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name();
        if name != "git-upload-pack" {
            std::os::unix::fs::symlink(entry.path(), dir.join(name)).unwrap();
        }
    }
    let body = format!(
        "{upload_pack_body}\nexec {} \"$@\"\n",
        shell_quoted(exec_path.join("git-upload-pack"))
    );
    timed_script(&dir.join("git-upload-pack"), &body);
}

pub(super) fn pid_alive(pid: i32) -> bool {
    Pid::from_raw(pid).is_some_and(|p| test_kill_process(p).is_ok())
}

pub(super) fn wait_pid_log_nonempty(log: &Path, timeout: Duration) -> Vec<i32> {
    wait_until("git helper to log its process ID", timeout, || {
        std::fs::read_to_string(log)
            .ok()
            .is_some_and(|s| !s.trim().is_empty())
    });
    std::fs::read_to_string(log)
        .unwrap()
        .split_whitespace()
        .map(|s| s.parse().unwrap())
        .collect()
}

#[test]
fn dropping_a_stream_without_waiting_reaps_its_child() {
    use rustix::io::Errno;
    use rustix::process::{WaitOptions, waitpid};

    let mut cmd = Command::new("/bin/sh");
    cmd.env_clear().args(["-c", "exit 0"]);
    let stream = StreamChild::spawn(cmd);
    let pid = stream.child.pid();
    drop(stream);
    assert!(matches!(
        waitpid(Some(pid), WaitOptions::NOHANG),
        Err(Errno::CHILD)
    ));
}
