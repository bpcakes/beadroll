use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use std::time::Duration;

use beadroll_test_support::{alongside, wait_until};

use super::*;
use crate::testing::{assert_reaped, git_script};
use crate::{Cancel, Deadline};

#[test]
fn a_full_input_pipe_can_be_cancelled_mid_request() {
    let home = tempfile::tempdir().unwrap();
    let env = git_script(home.path(), "read -r header; : > ready; kill -STOP $$");
    let cancel = Arc::new(Cancel::new().unwrap());
    let env = env.with_deadline(
        Deadline::after(Duration::from_secs(30)),
        Arc::clone(&cancel),
    );
    let mut session = Session::new(&env, &["mktree", "--batch"]);
    session.start().unwrap();
    let blocked = Arc::new(AtomicUsize::new(0));
    session.process.as_mut().unwrap().blocked_writes = Some(Arc::clone(&blocked));
    let pid = session.pid().unwrap();
    let data = vec![b'x'; 4 * 1024 * 1024];
    let (result, ()) = alongside(
        || {
            session.request(|process| {
                process.send(b"header\n")?;
                wait_until("git to stop reading", Duration::from_secs(10), || {
                    home.path().join("ready").exists()
                });
                process.send(&data)
            })
        },
        |finished| {
            wait_until(
                "writer to block on full pipe",
                Duration::from_secs(10),
                || finished() || blocked.load(Ordering::Acquire) > 0,
            );
            cancel.cancel();
        },
    );
    assert!(
        blocked.load(Ordering::Acquire) > 0,
        "test must reach nonblocking WouldBlock on the full pipe"
    );
    assert_eq!(result, Err(SessionError::Cancelled));
    assert!(session.pid().is_none());
    assert_reaped(pid);
    assert_eq!(session.start(), Err(SessionError::Cancelled));
}

#[test]
fn a_full_nonblocking_pipe_reports_broken_when_the_child_exits() {
    let home = tempfile::tempdir().unwrap();
    let env = git_script(home.path(), "read -r header; exit 0");
    let cancel = Arc::new(Cancel::new().unwrap());
    let env = env.with_deadline(Deadline::after(Duration::from_secs(30)), cancel);
    let mut session = Session::new(&env, &["mktree", "--batch"]);
    session.start().unwrap();
    let pid = session.pid().unwrap();
    let data = vec![b'x'; 4 * 1024 * 1024];
    let result = session.request(|process| {
        process.send(b"header\n")?;
        process.send(&data)
    });
    assert_eq!(result, Err(SessionError::Broken));
    assert!(session.pid().is_none());
    assert_reaped(pid);
}

#[test]
fn an_incomplete_reply_times_out_and_reaps_the_helper() {
    let home = tempfile::tempdir().unwrap();
    let env = git_script(home.path(), "printf 'first\\npar'; read -r more");
    let cancel = Arc::new(Cancel::new().unwrap());
    let warm = env.with_deadline(
        Deadline::after(Duration::from_secs(30)),
        Arc::clone(&cancel),
    );
    let mut session = Session::new(&warm, &["cat-file", "--batch-command"]);
    assert_eq!(session.request(Process::line).unwrap(), b"first");
    let pid = session.pid().unwrap();
    let short = Deadline::after(Duration::from_millis(200));
    session.env = env.with_deadline(short, cancel);
    if let Some(process) = session.process.as_mut() {
        process.limits = session.env.limits.clone();
    }
    assert_eq!(
        session.request(|process| process.exact(7)),
        Err(SessionError::Timeout)
    );
    assert!(session.pid().is_none());
    assert_reaped(pid);
    assert_eq!(session.start(), Err(SessionError::Timeout));
}

#[test]
fn large_exact_replies_preserve_buffered_prefix_and_direct_reads() {
    let home = tempfile::tempdir().unwrap();
    let payload_path = home.path().join("payload.bin");
    let payload: Vec<u8> = (0..(200 * 1024)).map(|i| (i % 251) as u8).collect();
    std::fs::write(&payload_path, &payload).unwrap();
    let env = git_script(
        home.path(),
        "printf 'header\\n'; /bin/cat payload.bin; printf '\\ntail\\n'",
    );
    let cancel = Arc::new(Cancel::new().unwrap());
    for candidate in [
        env.clone(),
        env.with_deadline(Deadline::after(Duration::from_secs(30)), cancel),
    ] {
        let mut session = Session::new(&candidate, &["cat-file", "--batch-command"]);
        let (header, body, nl, tail) = session
            .request(|process| {
                let header = process.line()?;
                let body = process.exact(payload.len() as u64)?;
                let nl = process.exact(1)?;
                let tail = process.line()?;
                Ok((header, body, nl, tail))
            })
            .unwrap();
        assert_eq!(header, b"header");
        assert_eq!(body, payload);
        assert_eq!(nl, b"\n");
        assert_eq!(tail, b"tail");
    }
}

#[test]
fn a_completed_reply_is_preserved_even_if_cancelled_before_returning() {
    let home = tempfile::tempdir().unwrap();
    let env = git_script(home.path(), "printf 'done\\n'; read -r more");
    let cancel = Arc::new(Cancel::new().unwrap());
    let limited = env.with_deadline(
        Deadline::after(Duration::from_secs(30)),
        Arc::clone(&cancel),
    );
    let mut session = Session::new(&limited, &["cat-file", "--batch-command"]);
    let reply = session.request(|process| {
        let line = process.line()?;
        cancel.cancel();
        Ok(line)
    });
    assert_eq!(reply, Ok(b"done".to_vec()));
    assert_eq!(session.request(Process::line), Err(SessionError::Cancelled));
}

#[test]
fn a_session_answers_question_after_question_and_is_reaped_when_dropped() {
    let (_dir, scratch) = crate::testing::scratch();
    let mut session = Session::new(&scratch, &["hash-object", "--stdin-paths"]);
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("hello");
    std::fs::write(&file, b"hello\n").unwrap();
    let mut request = file.as_os_str().as_encoded_bytes().to_vec();
    request.push(b'\n');
    for _ in 0..3 {
        let reply = session.request(|process| {
            process.send(&request)?;
            process.line()
        });
        assert_eq!(reply.unwrap(), b"ce013625030ba8dba906f756967f9e9ca394464a");
    }
    let pid = session.pid().unwrap();
    drop(session);
    crate::testing::assert_reaped(pid);
}

#[test]
fn a_git_that_dies_answers_nothing() {
    let (_dir, scratch) = crate::testing::scratch();
    let mut session = Session::new(&scratch, &["hash-object", "--stdin-paths"]);
    session.start().unwrap();
    let pid = session.pid().unwrap();
    let reply = session.request(|process| {
        process.send(b"/nonexistent/bead/file\n")?;
        process.line()
    });
    assert_eq!(reply, Err(SessionError::Broken));
    assert!(session.pid().is_none());
    crate::testing::assert_reaped(pid);
    session.start().unwrap();
    assert!(session.pid().is_some());
}

#[test]
fn an_oversized_line_poisons_and_reaps_the_session() {
    let (_dir, scratch) = crate::testing::scratch();
    let long = "a".repeat(LINE_LIMIT + 128);
    let mut session = Session::new(&scratch, &["--version"]);
    session
        .use_process(Process::start(&scratch, ["rev-parse", "--sq-quote", long.as_str()]).unwrap());
    let pid = session.pid().unwrap();
    assert_eq!(session.request(Process::line), Err(SessionError::Broken));
    assert!(session.pid().is_none());
    crate::testing::assert_reaped(pid);
    assert!(
        session
            .request(Process::line)
            .unwrap()
            .starts_with(b"git version ")
    );
}

#[test]
fn a_git_that_cannot_start_is_a_broken_session() {
    let empty = Env::new(
        [(
            std::ffi::OsString::from("PATH"),
            std::ffi::OsString::from("/nonexistent"),
        )],
        None,
        std::env::temp_dir(),
    )
    .unwrap();
    let mut session = Session::new(&empty, &["cat-file", "--batch"]);
    assert_eq!(session.start(), Err(SessionError::Broken));
    assert_eq!(session.request(Process::line), Err(SessionError::Broken));
    assert!(session.pid().is_none());
}
