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

use std::io::{BufRead as _, BufReader, Read as _};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStderr, ChildStdout, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use beadroll_test_support::{
    Json, exited_within, git, parse_json, path_text, shell_quoted, timed_script, within,
};
use rustix::process::{Pid, Signal, kill_process, test_kill_process};

pub(super) struct BoardEnv {
    pub(super) work: PathBuf,
    pub(super) home: PathBuf,
    pub(super) remote: PathBuf,
}

pub(super) fn init_board(root: &Path, alias: &str, prefix: &str) -> BoardEnv {
    let work = root.join("work");
    let home = root.join("home");
    let remote = root.join(format!("{alias}.git"));
    std::fs::create_dir_all(&work).unwrap();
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
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .expect_json();
    BoardEnv { work, home, remote }
}

pub(super) fn join_board(remote: &Path, work: &Path, home: &Path, alias: &str) {
    std::fs::create_dir_all(work).unwrap();
    crate::sandbox()
        .cmd(["board", "join", path_text(remote), "--alias", alias])
        .cwd(work)
        .env("BEAD_HOME", home)
        .expect_json();
}

pub(super) fn board_dir(work: &Path, home: &Path, alias: &str) -> String {
    let list = crate::sandbox()
        .cmd(["board", "list"])
        .cwd(work)
        .env("BEAD_HOME", home)
        .expect_json();
    list["boards"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["alias"].as_str() == Some(alias))
        .unwrap()["dir"]
        .as_str()
        .unwrap()
        .to_owned()
}

pub(super) fn post_msg(
    work: &Path,
    home: &Path,
    alias: &str,
    channel: &str,
    body: &str,
    handle: &str,
) -> Json {
    crate::sandbox()
        .cmd([
            "board", "post", channel, body, "--board", alias, "--as", handle,
        ])
        .cwd(work)
        .env("BEAD_HOME", home)
        .expect_json()
}

pub(super) fn reply_msg(
    work: &Path,
    home: &Path,
    alias: &str,
    thread_id: &str,
    body: &str,
    handle: &str,
) -> Json {
    crate::sandbox()
        .cmd([
            "board", "reply", thread_id, body, "--board", alias, "--as", handle,
        ])
        .cwd(work)
        .env("BEAD_HOME", home)
        .expect_json()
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

pub(super) struct StreamChild {
    child: Child,
    lines: Receiver<String>,
    stderr: Receiver<String>,
    _out_thread: JoinHandle<()>,
    _err_thread: JoinHandle<()>,
}

impl StreamChild {
    pub(super) fn spawn(mut cmd: Command) -> Self {
        let mut child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn board wait");
        let stdout = child.stdout.take().expect("piped stdout");
        let stderr = child.stderr.take().expect("piped stderr");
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
        let (err_tx, err_rx) = mpsc::channel();
        let err_thread = spawn_stderr_drain(stderr, err_tx);
        Self {
            child,
            lines,
            stderr: err_rx,
            _out_thread: out_thread,
            _err_thread: err_thread,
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
        let pid = Pid::from_child(&self.child);
        kill_process(pid, sig).expect("deliver signal to board wait");
    }

    pub(super) fn wait_exit(mut self, timeout: Duration) -> (ExitStatus, String) {
        let status = exited_within(&mut self.child, timeout)
            .unwrap_or_else(|| panic!("board wait did not exit within {timeout:?}"));
        let stderr = self
            .stderr
            .recv_timeout(Duration::from_secs(5))
            .unwrap_or_default();
        (status, stderr)
    }
}

pub(super) fn spawn_stderr_drain(
    mut stderr: ChildStderr,
    tx: mpsc::Sender<String>,
) -> JoinHandle<()> {
    std::thread::spawn(move || {
        let mut buf = String::new();
        let _ = stderr.read_to_string(&mut buf);
        let _ = tx.send(buf);
    })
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
    within(timeout, || {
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
