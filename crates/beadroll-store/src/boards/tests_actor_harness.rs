use std::ffi::{OsStr, OsString};
use std::sync::Arc;
use std::time::{Duration, Instant};

use beadroll_core::id::ReplicaId;
use beadroll_git::{Cancel, Deadline, Env};
use beadroll_test_support::{alongside, wait_until};

use super::tests_actor::{default_opts, identity, settings_with};
use super::*;
use crate::actor::{nearest_harness_in_env, run_ps_in_env};
use crate::error::Error;

#[test]
fn nearest_harness_in_env_and_run_ps_in_env_honor_limits_dir_and_multi_cancel() {
    let dir = tempfile::tempdir().unwrap();
    let base_env = Env::new(
        [(OsString::from("HOME"), dir.path().as_os_str().to_owned())],
        Some(dir.path().to_path_buf()),
        dir.path().to_path_buf(),
    )
    .unwrap();

    // 1. Pre-cancelled walk stops before calling ps.
    let cancel = Arc::new(Cancel::new().unwrap());
    cancel.cancel();
    let cancelled_env = base_env.tighten_limits(Deadline::Never, Some(&cancel));
    let err = nearest_harness_in_env(10, &cancelled_env, &|_, _| {
        panic!("ps must not be called when already cancelled")
    })
    .unwrap_err();
    assert_eq!(err, Error::Cancelled);

    // 2. Expired deadline stops before calling ps.
    let expired_env =
        base_env.tighten_limits(Deadline::At(Instant::now() - Duration::from_secs(1)), None);
    let err = nearest_harness_in_env(10, &expired_env, &|_, _| {
        panic!("ps must not be called when deadline expired")
    })
    .unwrap_err();
    assert_eq!(err, Error::Timeout);

    // 3. Callback cancelling token while returning a terminal harness still fails Cancelled.
    let mid_cancel = Arc::new(Cancel::new().unwrap());
    let mid_env = base_env.tighten_limits(Deadline::Never, Some(&mid_cancel));
    let err = nearest_harness_in_env(10, &mid_env, &|_, _| {
        mid_cancel.cancel();
        Ok(Some((0, "1 /usr/local/bin/codex\n".to_owned())))
    })
    .unwrap_err();
    assert_eq!(err, Error::Cancelled);

    // 4. Env::sleep_for wakes promptly when a secondary Cancel handle fires.
    let c1 = Arc::new(Cancel::new().unwrap());
    let c2 = Arc::new(Cancel::new().unwrap());
    let dual_env = base_env
        .tighten_limits(Deadline::Never, Some(&c1))
        .tighten_limits(Deadline::Never, Some(&c2));
    let entered = std::sync::atomic::AtomicBool::new(false);
    let (sleep_res, ()) = alongside(
        || {
            entered.store(true, std::sync::atomic::Ordering::Release);
            dual_env.sleep_for(Duration::from_secs(15))
        },
        |finished| {
            wait_until("sleep thread to enter", Duration::from_secs(5), || {
                finished() || entered.load(std::sync::atomic::Ordering::Acquire)
            });
            c2.cancel();
        },
    );
    assert!(matches!(sleep_res, Err(beadroll_git::Error::Cancelled)));

    // 5. run_ps_in_env resolves relative PATH=./bin against env.dir(), not ambient cwd.
    let rel_root = dir.path().join("rel_root");
    let rel_bin = rel_root.join("bin");
    std::fs::create_dir_all(&rel_bin).unwrap();
    beadroll_test_support::executable(rel_bin.join("ps"), "#!/bin/sh\necho '1 /usr/bin/codex'\n");
    let rel_env = Env::new(
        [(OsString::from("PATH"), OsString::from("./bin"))],
        Some(rel_root),
        dir.path().to_path_buf(),
    )
    .unwrap();
    let found = nearest_harness_in_env(1234, &rel_env, &run_ps_in_env).unwrap();
    assert_eq!(found, Some("codex"));
}

#[test]
fn run_ps_in_env_terminates_hung_and_chatty_children_on_cancel_timeout_and_cap() {
    let dir = tempfile::tempdir().unwrap();
    let bin = dir.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let started_flag = dir.path().join("started");
    let script = format!(
        "#!/bin/sh\n: > {}\nkill -STOP $$\n",
        beadroll_test_support::shell_quoted(&started_flag)
    );
    beadroll_test_support::executable(bin.join("ps"), script);
    let ps_env = Env::new(
        [(OsString::from("PATH"), bin.as_os_str().to_owned())],
        Some(dir.path().to_path_buf()),
        dir.path().to_path_buf(),
    )
    .unwrap();

    let live_cancel = Arc::new(Cancel::new().unwrap());
    let cancel_env =
        ps_env.tighten_limits(Deadline::after(Duration::from_secs(15)), Some(&live_cancel));
    let (res, ()) = alongside(
        || run_ps_in_env(1234, &cancel_env),
        |finished| {
            wait_until("stub ps to start", Duration::from_secs(5), || {
                finished() || started_flag.exists()
            });
            live_cancel.cancel();
        },
    );
    assert_eq!(res, Err(Error::Cancelled));

    let started = Instant::now();
    let timeout_env = ps_env.tighten_limits(Deadline::after(Duration::from_millis(80)), None);
    assert_eq!(run_ps_in_env(1234, &timeout_env), Err(Error::Timeout));
    assert!(started.elapsed() < Duration::from_secs(5));

    let stub_ps_env = |name: &str, body: &str| {
        let bin = dir.path().join(name);
        std::fs::create_dir_all(&bin).unwrap();
        beadroll_test_support::executable(bin.join("ps"), body);
        Env::new(
            [(OsString::from("PATH"), bin.as_os_str().to_owned())],
            Some(dir.path().to_path_buf()),
            dir.path().to_path_buf(),
        )
        .unwrap()
        .tighten_limits(Deadline::after(Duration::from_secs(5)), None)
    };
    let chatty_env = stub_ps_env(
        "chatty_bin",
        "#!/bin/sh\nline='0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef'\nwhile true; do printf '%s\\n' \"$line\"; done\n",
    );
    let chatty_started = Instant::now();
    // Runaway non-harness output fails closed instead of silently falling back to a human handle.
    assert!(matches!(
        run_ps_in_env(1234, &chatty_env),
        Err(Error::Config(_))
    ));
    assert!(chatty_started.elapsed() < Duration::from_secs(3));

    // Oversized argv of a recognized harness (> 16 KiB) is still identified from the 16 KiB prefix.
    let big_claude_env = stub_ps_env(
        "big_claude_bin",
        "#!/bin/sh\nprintf '1 /usr/local/bin/claude --prompt '\nline='0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef'\nwhile true; do printf '%s' \"$line\"; done\n",
    );
    assert_eq!(
        nearest_harness_in_env(1234, &big_claude_env, &run_ps_in_env).unwrap(),
        Some("claude")
    );

    // Oversized non-harness output naming a valid parent PID (`1 /bin/sh -c <16 KiB+>`) MUST also
    // fail closed instead of walking past truncated arguments.
    let big_parent_env = stub_ps_env(
        "big_parent_bin",
        "#!/bin/sh\nprintf '1 /bin/sh -c '\nline='0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef'\nwhile true; do printf '%s' \"$line\"; done\n",
    );
    assert!(matches!(
        nearest_harness_in_env(1234, &big_parent_env, &run_ps_in_env),
        Err(Error::Config(_))
    ));
}

#[test]
fn explicit_handle_preserves_review_identity_under_nested_env_and_project_on_ps_timeout() {
    let tmp = tempfile::tempdir().unwrap();
    let replica = ReplicaId::parse("12345678").unwrap();
    let plain = settings_with(tmp.path(), &[("USER", "oslogin")]);
    let mut write_opts = default_opts(replica);
    write_opts.as_handle = Some(OsStr::new("owner"));
    let mut read_opts = write_opts;
    read_opts.mode = BoardIdentityMode::Read;

    let envless_read = identity(&plain, read_opts).unwrap();
    let envless_write = derive_board_actor(&plain, write_opts, Deadline::Never, None, &|_| {
        Ok(Some("claude"))
    })
    .unwrap();
    assert_eq!(envless_write, envless_read);
    assert_eq!(envless_write.actor.agent, None);
    assert_eq!(envless_write.event_actor().agent.as_deref(), Some("claude"));
    let capped_write = derive_board_actor(&plain, write_opts, Deadline::Never, None, &|_| {
        Err(Error::Config("truncated ps".to_owned()))
    })
    .unwrap();
    assert_eq!(capped_write.event_actor().agent, None);

    let nested = settings_with(
        tmp.path(),
        &[
            ("CODEX_THREAD_ID", "codex-t"),
            ("CLAUDE_CODE_SESSION_ID", "claude-t"),
            ("BEAD_PROJECT", "DealSafe"),
        ],
    );

    let read_id = derive_board_actor(&nested, read_opts, Deadline::Never, None, &|_| {
        panic!("explicit read must skip ps")
    })
    .unwrap();
    let write_id = derive_board_actor(&nested, write_opts, Deadline::Never, None, &|_| {
        Ok(Some("claude"))
    })
    .unwrap();
    assert_eq!(read_id, write_id);
    assert_eq!(write_id.actor.agent.as_deref(), Some("codex"));
    assert_eq!(write_id.event_actor().agent.as_deref(), Some("claude"));
    assert_eq!(write_id.event_actor().thread.as_deref(), Some("claude-t"));

    // Project resolution runs before any optional ps probe, so a timed-out probe preserves
    // both BEAD_PROJECT and checkout configuration deterministically without relying on clocks.
    let project_only = settings_with(tmp.path(), &[("BEAD_PROJECT", "DealSafe")]);
    let timed_out_ps =
        derive_board_actor(&project_only, write_opts, Deadline::Never, None, &|_| {
            Err(Error::Timeout)
        })
        .unwrap();
    assert_eq!(timed_out_ps.project.as_deref(), Some("dealsafe"));
    assert_eq!(timed_out_ps.actor.project.as_deref(), Some("dealsafe"));
    assert_eq!(
        timed_out_ps.event_actor().project.as_deref(),
        Some("dealsafe")
    );
    assert_eq!(timed_out_ps.event_actor().agent, None);

    // Explicit BEAD_THREAD binds into review_thread and BoardIdentity equality even when only ps finds the harness.
    let s_alpha = settings_with(tmp.path(), &[("BEAD_THREAD", "alpha")]);
    let s_beta = settings_with(tmp.path(), &[("BEAD_THREAD", "beta")]);
    let read_alpha = identity(&s_alpha, read_opts).unwrap();
    let write_alpha = derive_board_actor(&s_alpha, write_opts, Deadline::Never, None, &|_| {
        Ok(Some("claude"))
    })
    .unwrap();
    let write_beta = derive_board_actor(&s_beta, write_opts, Deadline::Never, None, &|_| {
        Ok(Some("claude"))
    })
    .unwrap();
    assert_eq!(read_alpha.review_thread(), Some("alpha"));
    assert_eq!(read_alpha, write_alpha);
    assert_ne!(read_alpha, write_beta);
    assert_eq!(write_beta.event_actor().thread.as_deref(), Some("beta"));
}

#[test]
fn explicit_handle_resolves_checkout_project_before_ps_timeout() {
    let tmp = tempfile::tempdir().unwrap();
    let repo_dir = tmp.path().join("checkout-before-ps");
    std::fs::create_dir_all(&repo_dir).unwrap();
    beadroll_test_support::git(["init"], Some(&repo_dir));
    let config_path = repo_dir.join(".beadroll.json");
    std::fs::write(&config_path, "{\"project\":\"DealSafe\"}\n").unwrap();
    let checkout_settings = settings_with(&repo_dir, &[]);
    let mut write_opts = default_opts(ReplicaId::parse("11223344").unwrap());
    write_opts.as_handle = Some(OsStr::new("owner"));
    let resolved = derive_board_actor(
        &checkout_settings,
        write_opts,
        Deadline::Never,
        None,
        &|_| {
            std::fs::remove_file(&config_path).unwrap();
            Err(Error::Timeout)
        },
    )
    .unwrap();
    assert!(!config_path.exists());
    assert_eq!(resolved.project.as_deref(), Some("dealsafe"));
    assert_eq!(resolved.event_actor().project.as_deref(), Some("dealsafe"));
    assert_eq!(resolved.event_actor().agent, None);
}

#[test]
fn explicit_handle_write_tolerates_malformed_thread_and_ps_io_errors_but_propagates_cancel() {
    let tmp = tempfile::tempdir().unwrap();
    let replica = ReplicaId::parse("55667788").unwrap();
    let mut write_opts = default_opts(replica);
    write_opts.as_handle = Some(OsStr::new("owner"));
    let mut read_opts = write_opts;
    read_opts.mode = BoardIdentityMode::Read;

    // Under a ps-only harness with a malformed BEAD_THREAD, writes match reads by ignoring the
    // malformed thread instead of failing after confirmation.
    let bad_thread = settings_with(tmp.path(), &[("BEAD_THREAD", "bad@thread")]);
    let read_id = identity(&bad_thread, read_opts).unwrap();
    let write_id = derive_board_actor(&bad_thread, write_opts, Deadline::Never, None, &|_| {
        Ok(Some("claude"))
    })
    .unwrap();
    assert_eq!(write_id, read_id);
    assert_eq!(write_id.event_actor().agent.as_deref(), Some("claude"));
    assert_eq!(write_id.event_actor().thread, None);

    // Non-Cancelled ps I/O failures degrade to the already-validated base actor.
    let plain = settings_with(tmp.path(), &[("USER", "oslogin")]);
    let io_fallback = derive_board_actor(&plain, write_opts, Deadline::Never, None, &|_| {
        Err(Error::Io(beadroll_git::IoError::at(
            &std::io::Error::new(std::io::ErrorKind::PermissionDenied, "denied"),
            "ps",
        )))
    })
    .unwrap();
    assert_eq!(io_fallback.event_actor().agent, None);

    // Cancellation still propagates out of the write-time ps probe.
    let cancelled = derive_board_actor(&plain, write_opts, Deadline::Never, None, &|_| {
        Err(Error::Cancelled)
    })
    .unwrap_err();
    assert_eq!(cancelled, Error::Cancelled);
}
