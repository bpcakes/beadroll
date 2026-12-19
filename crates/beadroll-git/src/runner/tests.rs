use std::time::Instant;

use super::*;

fn env_at(dir: Option<PathBuf>, tmp: PathBuf) -> Env {
    let path = std::env::var_os("PATH").unwrap_or_default();
    Env::new([(OsString::from("PATH"), path)], dir, tmp).unwrap()
}

#[test]
fn a_start_directory_that_is_gone_is_named() {
    let (scratch, _) = crate::testing::scratch();
    let gone = scratch.path().join("deleted-worktree");
    let error = env_at(Some(gone), scratch.path().to_path_buf())
        .git(["--version"])
        .run()
        .unwrap_err();
    assert!(error.to_string().contains("deleted-worktree"), "{error}");
}

#[test]
fn a_temporary_directory_that_is_missing_is_named() {
    let (scratch, _) = crate::testing::scratch();
    let missing = scratch.path().join("no-tmp-here");
    let error = env_at(None, missing).git(["--version"]).run().unwrap_err();
    assert!(error.to_string().contains("no-tmp-here"), "{error}");
}

#[test]
fn a_failure_names_the_command_and_what_git_said() {
    let (_dir, scratch) = crate::testing::scratch();
    let error = scratch
        .git(["rev-parse", "--verify", "refs/nothing/here"])
        .check()
        .unwrap_err();
    match error {
        Error::Failed { command, said } => {
            assert_eq!(command, "rev-parse --verify");
            assert!(said.contains("fatal") || said.contains("Needed"), "{said}");
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn input_reaches_git_and_output_comes_back_whole() {
    let (_dir, scratch) = crate::testing::scratch();
    let sha = scratch
        .git(["hash-object", "--stdin"])
        .input(b"hello\n".to_vec())
        .string()
        .unwrap();
    assert_eq!(sha, "ce013625030ba8dba906f756967f9e9ca394464a");
}

#[test]
fn a_signal_death_reads_killed_by_its_name() {
    let (_dir, shell) = crate::testing::scratch();
    let error = shell
        .git(["-c", "alias.die=!kill -9 $$", "die"])
        .check()
        .unwrap_err();
    let Error::Failed { said, .. } = error else {
        panic!("{error:?}");
    };
    assert!(
        said.contains("SIGKILL") || said.contains("signal"),
        "{said}"
    );
}

#[test]
fn a_signal_ends_git_killed_and_its_own_exit_does_not() {
    let tmp = std::env::temp_dir();
    let (out, err) = (
        tempfile::tempfile_in(&tmp).unwrap(),
        tempfile::tempfile_in(&tmp).unwrap(),
    );
    let none = Limits::default();
    let killed = finished(
        ExitStatus::from_raw(libc::SIGKILL),
        &out,
        &err,
        &tmp,
        &none,
        None,
    )
    .unwrap();
    assert!(killed.killed() && !killed.success());
    let exited = finished(
        ExitStatus::from_raw(128 << 8),
        &out,
        &err,
        &tmp,
        &none,
        None,
    )
    .unwrap();
    assert!(!exited.killed() && !exited.success());
    assert_eq!(exited.ended, Ended::Exit(128));
    assert_eq!(killed.ended, Ended::Signal(libc::SIGKILL));
    let error = killed.failed(&[OsStr::new("cat-file"), OsStr::new("blob")]);
    assert_eq!(error.to_string(), "git cat-file blob: killed by SIGKILL");
}

#[test]
fn large_output_collection_honors_shared_deadline_and_cancellation() {
    let scratch = tempfile::tempdir().unwrap();
    let mut out = tempfile::tempfile_in(scratch.path()).unwrap();
    out.write_all(&vec![b'a'; 2 * 1024 * 1024]).unwrap();
    let err = tempfile::tempfile_in(scratch.path()).unwrap();
    let cancel = Arc::new(Cancel::new().unwrap());
    let expired = Limits::with_deadline(Deadline::At(Instant::now()), Arc::clone(&cancel));
    assert_eq!(
        finished(
            ExitStatus::from_raw(0),
            &out,
            &err,
            scratch.path(),
            &expired,
            None,
        ),
        Err(Error::DeadlineExceeded)
    );
    cancel.cancel();
    let cancelled = Limits::with_deadline(Deadline::Never, cancel);
    assert_eq!(
        finished(
            ExitStatus::from_raw(0),
            &out,
            &err,
            scratch.path(),
            &cancelled,
            None,
        ),
        Err(Error::Cancelled)
    );
}

#[test]
fn a_timeout_reads_in_seconds_to_the_millisecond() {
    let read = [
        (45.0, "45"),
        (10.0, "10"),
        (100.0, "100"),
        (1.0, "1"),
        (2.5, "2.5"),
        (0.2, "0.2"),
        (0.25, "0.25"),
        (0.1234, "0.123"),
        (0.0, "0"),
    ];
    for (timeout, shown) in read {
        assert_eq!(
            seconds(Duration::from_secs_f64(timeout)),
            shown,
            "{timeout}"
        );
    }
}

#[test]
fn a_missing_git_is_an_io_error_naming_git() {
    let empty = Env::new(
        [(OsString::from("PATH"), OsString::from("/nonexistent"))],
        None,
        std::env::temp_dir(),
    )
    .unwrap();
    let error = empty.git(["--version"]).run().unwrap_err();
    assert_eq!(error.to_string(), "No such file or directory: git");
}

#[test]
fn a_failed_output_read_names_the_capture_directory() {
    let (scratch, _) = crate::testing::scratch();
    let tmp = scratch.path().join("capture-tmp");
    std::fs::create_dir(&tmp).unwrap();
    let path = scratch.path().join("write-only-out");
    std::fs::write(&path, b"stdout").unwrap();
    let write_only = File::options().write(true).open(&path).unwrap();
    let err = tempfile::tempfile_in(&tmp).unwrap();
    let error = finished(
        ExitStatus::from_raw(0),
        &write_only,
        &err,
        &tmp,
        &Limits::default(),
        None,
    )
    .unwrap_err();
    let Error::Io(io_error) = error else {
        panic!("{error:?}");
    };
    assert_eq!(io_error.path.as_deref(), Some(tmp.as_path()));
}

fn probe(env: &Env, args: &[&str], timeout: Duration, cap: usize) -> Result<Output, Error> {
    let env = env.tighten_limits(Deadline::after(timeout), None);
    let mut command = Command::new("/bin/sh");
    command.args(args);
    let capture = ProcessCapture::prepare(&env, &mut command, cap)?;
    capture.run(|| command.spawn().map_err(|e| spawn_error(&command, &e)))
}

#[test]
fn diagnostic_timeouts_do_not_render_the_command_as_git_or_expose_arguments() {
    let (_dir, env) = crate::testing::scratch();
    let result = probe(
        &env,
        &["-c", "kill -STOP $$", "private-argument"],
        Duration::from_millis(100),
        16,
    );
    assert_eq!(result, Err(Error::DeadlineExceeded));
}

#[test]
fn diagnostic_capture_caps_each_stream_and_preserves_nonzero_status_and_cancellation() {
    let (_dir, env) = crate::testing::scratch();
    let args = ["-c", "printf 'abcde'; printf '12345' >&2; exit 42"];
    let result = probe(&env, &args, Duration::from_secs(5), 3).unwrap();
    assert_eq!(result.ended, Ended::Exit(42));
    assert_eq!(result.stdout, b"abc");
    assert_eq!(result.stderr, b"123");
    let cancel = Arc::new(Cancel::new().unwrap());
    cancel.cancel();
    let cancelled = env.with_deadline(Deadline::Never, cancel);
    assert_eq!(
        probe(&cancelled, &args, Duration::from_secs(5), 3),
        Err(Error::Cancelled)
    );
}
