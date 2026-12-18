use std::fs::{File, OpenOptions};
use std::io::{Read as _, Write as _};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::Path;
use std::process::Stdio;
use std::time::{Duration, Instant};

use beadroll_store::layout;
use beadroll_test_support::{Sandbox, exited_within};
use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
use rustix::io::{Errno, dup, write};
use rustix::pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt};

use super::{init_board, init_git_checkout, make_bare_remote, store_dir_for};

fn has_nonblock(fd: impl AsFd) -> bool {
    fcntl_getfl(fd).unwrap().contains(OFlags::NONBLOCK)
}

pub(super) fn make_pty_pair() -> (OwnedFd, std::path::PathBuf) {
    let master = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY).expect("openpt");
    grantpt(&master).expect("grantpt");
    unlockpt(&master).expect("unlockpt");
    let name = ptsname(&master, Vec::new()).expect("ptsname");
    let path = std::path::PathBuf::from(name.to_str().expect("utf-8 pts path"));
    (master, path)
}

fn fill_nonblocking_fd(fd: impl AsFd) {
    let chunk = [b'x'; 4096];
    let mut rounds = 0usize;
    loop {
        match write(&fd, &chunk) {
            Ok(0) => break,
            Ok(_) => {
                rounds += 1;
                if rounds > 4096 {
                    break;
                }
            }
            Err(Errno::AGAIN | Errno::INTR) => break,
            Err(err) => panic!("unexpected write error while filling buffer: {err}"),
        }
    }
}

pub(super) fn setup_hook_board(
    sandbox: &Sandbox,
    name: &str,
) -> (std::path::PathBuf, std::path::PathBuf, String) {
    let root = sandbox.root().join(name);
    let work = root.join("repo");
    let home = root.join("home");
    init_git_checkout(&work, "https://example.com/org/repo.git");
    let remote = make_bare_remote(&root, "io.git");
    init_board(sandbox, &work, &home, &remote, "team");
    let posted = sandbox
        .cmd([
            "board",
            "post",
            "repo/alerts",
            "Unread item for hook IO test",
            "--kind",
            "approval",
            "--ask",
            "claude-repo",
            "--as",
            "alice",
        ])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .expect_json();
    let tid = posted["id"].as_str().unwrap().to_owned();
    (work, home, tid)
}

pub(super) fn run_hook_with_stdio(
    sandbox: &Sandbox,
    work: &Path,
    home: &Path,
    args: &[&str],
    stdin: Stdio,
    stdout: Stdio,
    limit: Duration,
) -> (i32, Vec<u8>, Vec<u8>, Duration) {
    let mut cmd = sandbox
        .cmd(args.iter().copied())
        .cwd(work)
        .env("BEAD_HOME", home)
        .env("BEAD_PROJECT", "repo")
        .command();
    cmd.stdin(stdin).stdout(stdout).stderr(Stdio::piped());
    let started = Instant::now();
    let mut child = cmd.spawn().expect("spawn bead board hook");
    let status = exited_within(&mut child, limit).unwrap_or_else(|| {
        let _ = child.kill();
        let _ = child.wait();
        panic!("bead board hook {args:?} hung past {limit:?}");
    });
    let elapsed = started.elapsed();
    let mut out_bytes = Vec::new();
    if let Some(mut out) = child.stdout.take() {
        let _ = out.read_to_end(&mut out_bytes);
    }
    let mut err_bytes = Vec::new();
    if let Some(mut err) = child.stderr.take() {
        let _ = err.read_to_end(&mut err_bytes);
    }
    (status.code().unwrap_or(-1), out_bytes, err_bytes, elapsed)
}

#[test]
fn board_hook_handles_regular_file_dev_null_and_pty_stdin_without_mutating_flags() {
    let sandbox = crate::sandbox();
    let (work, home, tid) = setup_hook_board(&sandbox, "hook-tty-null");

    // Regular file stdout exercises the direct FileType::RegularFile write path.
    let out_file_path = work.join("hook-notice.txt");
    let out_file = File::create(&out_file_path).unwrap();
    let (code, _, err, elapsed) = run_hook_with_stdio(
        &sandbox,
        &work,
        &home,
        &["board", "hook", "claude", "--timeout", "1s"],
        Stdio::null(),
        Stdio::from(out_file),
        Duration::from_secs(5),
    );
    assert_eq!(code, 0);
    assert!(err.is_empty(), "{err:?}");
    assert!(elapsed < Duration::from_secs(3));
    let written = std::fs::read_to_string(&out_file_path).unwrap();
    assert!(written.contains(&tid), "{written:?}");

    let null_in = File::open("/dev/null").unwrap();
    let null_out = OpenOptions::new().write(true).open("/dev/null").unwrap();
    let null_out_check = dup(&null_out).unwrap();
    let (code, _, err, elapsed) = run_hook_with_stdio(
        &sandbox,
        &work,
        &home,
        &["board", "hook", "claude", "--timeout", "1s"],
        Stdio::from(null_in),
        Stdio::from(null_out),
        Duration::from_secs(5),
    );
    assert_eq!(code, 0);
    assert!(err.is_empty(), "{err:?}");
    assert!(elapsed < Duration::from_secs(3));
    assert!(!has_nonblock(&null_out_check));

    let (_pty_in_master, pty_in_path) = make_pty_pair();
    let pty_in_slave = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOCTTY)
        .open(&pty_in_path)
        .unwrap();
    let pty_in_check = dup(&pty_in_slave).unwrap();
    let (code, out, err, elapsed) = run_hook_with_stdio(
        &sandbox,
        &work,
        &home,
        &["board", "hook", "claude", "--timeout", "1s"],
        Stdio::from(pty_in_slave),
        Stdio::piped(),
        Duration::from_secs(5),
    );
    assert_eq!(code, 0);
    assert!(err.is_empty(), "{err:?}");
    assert!(elapsed < Duration::from_secs(3));
    assert!(String::from_utf8_lossy(&out).contains(&tid));
    assert!(!has_nonblock(&pty_in_check));
}

#[test]
#[ignore = "requires a controlling terminal (/dev/tty)"]
fn board_hook_handles_controlling_dev_tty_without_mutating_flags() {
    let sandbox = crate::sandbox();
    let (work, home, tid) = setup_hook_board(&sandbox, "hook-dev-tty");
    let dev_tty = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOCTTY)
        .open("/dev/tty")
        .expect("controlling /dev/tty must be available when running ignored tty test");
    let tty_check = dup(&dev_tty).unwrap();
    let (code, out, err, elapsed) = run_hook_with_stdio(
        &sandbox,
        &work,
        &home,
        &["board", "hook", "claude", "--timeout", "1s"],
        Stdio::from(dev_tty),
        Stdio::piped(),
        Duration::from_secs(5),
    );
    assert_eq!(code, 0);
    assert!(err.is_empty(), "{err:?}");
    assert!(elapsed < Duration::from_secs(3));
    assert!(String::from_utf8_lossy(&out).contains(&tid));
    assert!(!has_nonblock(&tty_check));
}

#[test]
fn board_hook_bounds_undrained_pty_and_full_stdout_pipe_without_mutating_flags() {
    let sandbox = crate::sandbox();
    let (work, home, _) = setup_hook_board(&sandbox, "hook-stdout-bounds");

    let (_pty_out_master, pty_out_path) = make_pty_pair();
    let slave_filler = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOCTTY | libc::O_NONBLOCK)
        .open(&pty_out_path)
        .unwrap();
    fill_nonblocking_fd(&slave_filler);
    drop(slave_filler);
    let slave_blocking = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOCTTY)
        .open(&pty_out_path)
        .unwrap();
    let slave_check = dup(&slave_blocking).unwrap();
    assert!(!has_nonblock(&slave_check));
    let (code, _, err, elapsed) = run_hook_with_stdio(
        &sandbox,
        &work,
        &home,
        &["board", "hook", "claude", "--timeout", "300ms"],
        Stdio::null(),
        Stdio::from(slave_blocking),
        Duration::from_secs(4),
    );
    assert_eq!(code, 0);
    assert!(err.is_empty(), "{err:?}");
    assert!(
        elapsed < Duration::from_secs(3),
        "undrained PTY stdout blocked hook for {elapsed:?}"
    );
    assert!(
        !has_nonblock(&slave_check),
        "hook must never mutate fd 1 O_NONBLOCK on PTY"
    );

    let (_pipe_r, pipe_w) = rustix::pipe::pipe().unwrap();
    let orig_flags = fcntl_getfl(&pipe_w).unwrap();
    fcntl_setfl(&pipe_w, orig_flags | OFlags::NONBLOCK).unwrap();
    fill_nonblocking_fd(&pipe_w);
    fcntl_setfl(&pipe_w, orig_flags & !OFlags::NONBLOCK).unwrap();
    let pipe_w_check = dup(&pipe_w).unwrap();
    assert!(!has_nonblock(&pipe_w_check));
    let (code, _, err, elapsed) = run_hook_with_stdio(
        &sandbox,
        &work,
        &home,
        &["board", "hook", "claude", "--timeout", "300ms"],
        Stdio::null(),
        Stdio::from(pipe_w),
        Duration::from_secs(4),
    );
    assert_eq!(code, 0);
    assert!(err.is_empty(), "{err:?}");
    assert!(
        elapsed < Duration::from_secs(3),
        "full stdout pipe blocked hook for {elapsed:?}"
    );
    assert!(
        !has_nonblock(&pipe_w_check),
        "hook must never mutate fd 1 O_NONBLOCK on pipe"
    );
}

#[test]
fn board_hook_bounds_open_partial_and_oversized_stdin_pipes() {
    let sandbox = crate::sandbox();
    let (work, home, tid) = setup_hook_board(&sandbox, "hook-stdin-bounds");

    let (open_r, _open_w) = rustix::pipe::pipe().unwrap();
    let open_r_check = dup(&open_r).unwrap();
    let (code, out, err, elapsed) = run_hook_with_stdio(
        &sandbox,
        &work,
        &home,
        &["board", "hook", "claude", "--timeout", "2s"],
        Stdio::from(open_r),
        Stdio::piped(),
        Duration::from_secs(4),
    );
    assert_eq!(code, 0);
    assert!(err.is_empty(), "{err:?}");
    assert!(
        elapsed < Duration::from_secs(2),
        "open pipe took {elapsed:?}"
    );
    assert!(String::from_utf8_lossy(&out).contains(&tid));
    assert!(!has_nonblock(&open_r_check));

    let (part_r, part_w) = rustix::pipe::pipe().unwrap();
    let part_r_check = dup(&part_r).unwrap();
    let mut part_writer = File::from(part_w);
    part_writer
        .write_all(br#"{"session_id":"incomplete"#)
        .unwrap();
    part_writer.flush().unwrap();
    let (code, out, err, elapsed) = run_hook_with_stdio(
        &sandbox,
        &work,
        &home,
        &["board", "hook", "claude", "--timeout", "2s"],
        Stdio::from(part_r),
        Stdio::piped(),
        Duration::from_secs(4),
    );
    drop(part_writer);
    assert_eq!(code, 0);
    assert!(err.is_empty(), "{err:?}");
    assert!(
        elapsed < Duration::from_secs(2),
        "partial JSON took {elapsed:?}"
    );
    assert!(String::from_utf8_lossy(&out).contains(&tid));
    assert!(!has_nonblock(&part_r_check));

    let big_payload = format!("{{\"pad\":\"{}\"}}", "z".repeat(96 * 1024));
    let oversized = sandbox
        .cmd(["board", "hook", "claude", "--timeout", "2s"])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .env("BEAD_PROJECT", "repo")
        .stdin(big_payload.into_bytes())
        .run();
    oversized.assert_ok();
    assert!(oversized.stderr.is_empty());
    assert!(oversized.stdout.contains(&tid), "{:?}", oversized.stdout);
}

#[test]
fn board_hook_parses_open_pipe_session_id_json_without_writing_cursors() {
    let sandbox = crate::sandbox();
    let (work, home, _) = setup_hook_board(&sandbox, "hook-session-id");
    let store_dir = store_dir_for(&home, "team");

    let own_post = sandbox
        .cmd([
            "board",
            "post",
            "repo/eng",
            "Posted by sess-one",
            "--kind",
            "question",
            "--ask",
            "claude-repo",
        ])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .env("BEAD_PROJECT", "repo")
        .env("BEAD_AGENT", "claude")
        .env("BEAD_THREAD", "sess-one")
        .expect_json();
    let own_tid = own_post["id"].as_str().unwrap().to_owned();

    sandbox
        .cmd(["board", "inbox"])
        .cwd(&work)
        .env("BEAD_HOME", &home)
        .env("BEAD_PROJECT", "repo")
        .env("BEAD_AGENT", "claude")
        .env("BEAD_THREAD", "sess-one")
        .expect_json();

    let (sess1_r, sess1_w) = rustix::pipe::pipe().unwrap();
    let mut sess1_writer = File::from(sess1_w);
    sess1_writer
        .write_all(b"{\"session_id\":\"sess-one\"}\n")
        .unwrap();
    sess1_writer.flush().unwrap();
    let (code, out, err, _) = run_hook_with_stdio(
        &sandbox,
        &work,
        &home,
        &["board", "hook", "claude", "--timeout", "2s"],
        Stdio::from(sess1_r),
        Stdio::piped(),
        Duration::from_secs(4),
    );
    drop(sess1_writer);
    assert_eq!(code, 0);
    assert!(err.is_empty());
    assert!(
        out.is_empty(),
        "sess-one must not be notified of its own message: {:?}",
        String::from_utf8_lossy(&out)
    );

    let cursors_dir = store_dir.join(layout::BOARD_CURSORS);
    let cursor_files_before: Vec<_> = std::fs::read_dir(&cursors_dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();

    let (sess3_r, sess3_w) = rustix::pipe::pipe().unwrap();
    let mut sess3_writer = File::from(sess3_w);
    sess3_writer
        .write_all(b"{\"session_id\":\"sess-three\"}\n")
        .unwrap();
    sess3_writer.flush().unwrap();
    let (code, out, err, _) = run_hook_with_stdio(
        &sandbox,
        &work,
        &home,
        &["board", "hook", "claude", "--timeout", "2s"],
        Stdio::from(sess3_r),
        Stdio::piped(),
        Duration::from_secs(4),
    );
    drop(sess3_writer);
    assert_eq!(code, 0);
    assert!(err.is_empty());
    assert!(
        String::from_utf8_lossy(&out).contains(&own_tid),
        "sess-three must see sess-one's thread {own_tid}: {:?}",
        String::from_utf8_lossy(&out)
    );

    let cursor_files_after: Vec<_> = std::fs::read_dir(&cursors_dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(
        cursor_files_before, cursor_files_after,
        "hook must never write new cursor files"
    );
}
