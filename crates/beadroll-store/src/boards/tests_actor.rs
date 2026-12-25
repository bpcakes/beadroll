use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use beadroll_core::id::ReplicaId;
use beadroll_git::{Cancel, Deadline, Env};
use beadroll_test_support::{alongside, wait_until};

use super::*;
use crate::actor::{detect_actor, nearest_harness_in_env, run_ps_in_env};
use crate::error::Error;
use crate::settings::Settings;

fn settings_with(home: &Path, vars: &[(&str, &str)]) -> Settings {
    let mut map = BTreeMap::from([
        (
            OsString::from("PATH"),
            std::env::var_os("PATH").unwrap_or_default(),
        ),
        (OsString::from("HOME"), home.as_os_str().to_owned()),
        (OsString::from("GIT_CONFIG_NOSYSTEM"), OsString::from("1")),
    ]);
    for (k, v) in vars {
        map.insert(OsString::from(k), OsString::from(v));
    }
    Settings::from_process(
        map,
        Some(home.to_path_buf()),
        home.as_os_str().to_owned(),
        home.to_path_buf(),
        &|_| None,
    )
    .unwrap()
}

fn default_opts(replica: ReplicaId) -> BoardActorOptions<'static> {
    BoardActorOptions {
        as_handle: None,
        actor_flag: None,
        mode: BoardIdentityMode::Write,
        terminal: TerminalPresence::Interactive,
        harness_probe: HarnessProbe::Allow,
        board_handle: None,
        machine_handle: None,
        store_replica: replica,
        explicit_project: None,
    }
}

fn identity(settings: &Settings, opts: BoardActorOptions<'_>) -> Result<BoardIdentity, Error> {
    derive_board_actor(settings, opts, Deadline::Never, None, &|_| Ok(None))
}

#[test]
fn nested_harnesses_keep_the_selected_agent_and_session_together() {
    let tmp = tempfile::tempdir().unwrap();
    let settings = settings_with(
        tmp.path(),
        &[
            ("CLAUDE_CODE_SESSION_ID", "claude-thread"),
            ("CODEX_THREAD_ID", "codex-thread"),
        ],
    );
    let mut opts = default_opts(ReplicaId::parse("deadbeef").unwrap());
    opts.explicit_project = Some("beadroll");
    for (nearest, agent, thread) in [
        (Some("claude"), "claude", "claude-thread"),
        (Some("cursor"), "codex", "codex-thread"),
        (None, "codex", "codex-thread"),
    ] {
        let id =
            derive_board_actor(&settings, opts, Deadline::Never, None, &|_| Ok(nearest)).unwrap();
        assert_eq!(id.actor.agent.as_deref(), Some(agent));
        assert_eq!(id.actor.thread.as_deref(), Some(thread));
        assert_eq!(
            id.caller.key(),
            format!("session:{agent}:{thread}:{agent}-beadroll")
        );
    }
}

#[test]
fn bead_agent_human_rejected_strictly_on_boards_while_format1_detect_actor_unchanged() {
    let tmp = tempfile::tempdir().unwrap();
    let replica = ReplicaId::parse("12345678").unwrap();
    let s = settings_with(tmp.path(), &[("BEAD_AGENT", "human")]);

    // Format 1 detect_actor remains untouched.
    let f1 = detect_actor(&s, None, &|| None);
    assert_eq!(
        f1.value.get("agent").and_then(|v| v.as_str()),
        Some("human")
    );
    assert!(f1.problem().is_none());

    // Board identity strictly rejects BEAD_AGENT=human on both reads and writes (even with --as).
    for mode in [BoardIdentityMode::Read, BoardIdentityMode::Write] {
        let mut opts = default_opts(replica);
        opts.mode = mode;
        opts.as_handle = Some(OsStr::new("georg"));
        let err = identity(&s, opts).unwrap_err();
        assert!(matches!(err, Error::Config(_)), "{err:?}");
        assert!(!err.to_string().contains("--as"), "{err}");
    }

    // Mixed-case BEAD_AGENT is slugified on reads but rejected on writes.
    let mixed_agent = settings_with(tmp.path(), &[("BEAD_AGENT", "Codex")]);
    let mut read_opts = default_opts(replica);
    read_opts.mode = BoardIdentityMode::Read;
    let read_id = identity(&mixed_agent, read_opts).unwrap();
    assert_eq!(read_id.actor.agent.as_deref(), Some("codex"));
    assert!(identity(&mixed_agent, default_opts(replica)).is_err());
}

#[test]
fn handle_precedence_read_vs_write_validation_and_headless_human_guard() {
    let tmp = tempfile::tempdir().unwrap();
    let replica = ReplicaId::parse("12345678").unwrap();

    // Precedence: --as > --actor > BEAD_ACTOR.
    let s = settings_with(
        tmp.path(),
        &[("BEAD_ACTOR", "env_user"), ("USER", "oslogin")],
    );
    let mut opts = default_opts(replica);
    opts.as_handle = Some(OsStr::new("as_user"));
    opts.actor_flag = Some(OsStr::new("flag_user"));
    // Explicit handles skip nearest_harness ps probing on reads, while writes still probe
    // parent processes so env-stripped agent sessions remain agent-stamped.
    let mut read_explicit = opts;
    read_explicit.mode = BoardIdentityMode::Read;
    let id = derive_board_actor(&s, read_explicit, Deadline::Never, None, &|_| {
        panic!("nearest_harness must not run on reads when an explicit handle is provided")
    })
    .unwrap();
    assert_eq!(id.actor.name, "as_user");
    assert_eq!(id.caller.key(), "handle:as_user");

    opts.as_handle = None;
    let id = identity(&s, opts).unwrap();
    assert_eq!(id.actor.name, "flag_user");

    // Empty explicit --as "" or --actor "" MUST fail instead of falling through to BEAD_ACTOR.
    opts.as_handle = Some(OsStr::new(""));
    assert!(identity(&s, opts).is_err());
    opts.as_handle = None;
    opts.actor_flag = Some(OsStr::new(""));
    assert!(identity(&s, opts).is_err());

    // Mixed-case Format 1 BEAD_ACTOR: rejected on Write with --as hint, slugified on Read.
    let mixed = settings_with(tmp.path(), &[("BEAD_ACTOR", "Georg Seibt")]);
    let write_err = identity(&mixed, default_opts(replica)).unwrap_err();
    assert!(write_err.to_string().contains("--as"), "{write_err}");

    let mut read_opts = default_opts(replica);
    read_opts.mode = BoardIdentityMode::Read;
    let read_id = identity(&mixed, read_opts).unwrap();
    assert_eq!(read_id.actor.name, "georg-seibt");

    // Reserved "all" rejected on both read and write.
    let all_env = settings_with(tmp.path(), &[("BEAD_ACTOR", "all")]);
    assert!(identity(&all_env, read_opts).is_err());
    assert!(identity(&all_env, default_opts(replica)).is_err());

    // Human defaults: per-board handle > machine handle > slugified os_login.
    let human_env = settings_with(tmp.path(), &[("USER", "Georg_Local")]);
    let mut h_opts = default_opts(replica);
    h_opts.board_handle = Some("board_boss");
    h_opts.machine_handle = Some("machine_boss");
    let h1 = identity(&human_env, h_opts).unwrap();
    assert_eq!(h1.actor.name, "board_boss");

    h_opts.board_handle = None;
    let h2 = identity(&human_env, h_opts).unwrap();
    assert_eq!(h2.actor.name, "machine_boss");

    h_opts.machine_handle = None;
    let h3 = identity(&human_env, h_opts).unwrap();
    assert_eq!(h3.actor.name, "georg_local");

    // Headless human writers rejected without explicit override or BEAD_AGENT; headless reads allowed.
    let mut headless_write = h_opts;
    headless_write.terminal = TerminalPresence::Headless;
    assert!(identity(&human_env, headless_write).is_err());
    let mut headless_read = headless_write;
    headless_read.mode = BoardIdentityMode::Read;
    let hr = identity(&human_env, headless_read).unwrap();
    assert_eq!(hr.actor.name, "georg_local");
}

#[test]
fn agents_never_use_human_registry_handles_and_probe_nearest_harness_outside_hook() {
    let tmp = tempfile::tempdir().unwrap();
    let replica = ReplicaId::parse("deadbeef").unwrap();

    // Ephemeral Claude session with registry handles configured MUST NOT use georg.
    let claude_env = settings_with(
        tmp.path(),
        &[
            ("CLAUDE_CODE_SESSION_ID", "sess-42"),
            ("BEAD_PROJECT", "BeadRoll"),
            ("USER", "georg"),
        ],
    );
    let mut opts = default_opts(replica);
    opts.board_handle = Some("georg");
    opts.machine_handle = Some("georg");
    opts.terminal = TerminalPresence::Headless;
    let id = identity(&claude_env, opts).unwrap();
    assert_eq!(id.actor.name, "claude-beadroll");
    assert_eq!(id.actor.agent.as_deref(), Some("claude"));
    assert_eq!(id.actor.thread.as_deref(), Some("sess-42"));
    assert_eq!(id.caller.key(), "session:claude:sess-42:claude-beadroll");

    // Outside checkout -> falls back to <agent>-<store_replica>.
    let no_proj_env = settings_with(tmp.path(), &[("CLAUDECODE", "1")]);
    let detached = no_proj_env.detached().unwrap();
    let id_outside = identity(&detached, opts).unwrap();
    assert_eq!(id_outside.actor.name, "claude-deadbeef");
    assert_eq!(id_outside.caller.key(), "handle:claude-deadbeef");

    // Undetected harness in a pty: HarnessProbe::Allow probes nearest_harness so it doesn't use georg;
    // HarnessProbe::Skip (hook) skips probing.
    let pty_env = settings_with(tmp.path(), &[("USER", "georg")]);
    let pty_detached = pty_env.detached().unwrap();
    let mut allow_opts = default_opts(replica);
    allow_opts.machine_handle = Some("georg");
    let probed = derive_board_actor(&pty_detached, allow_opts, Deadline::Never, None, &|_| {
        Ok(Some("codex"))
    })
    .unwrap();
    assert_eq!(probed.actor.name, "codex-deadbeef");

    let mut skip_opts = allow_opts;
    skip_opts.harness_probe = HarnessProbe::Skip;
    let skipped = derive_board_actor(&pty_detached, skip_opts, Deadline::Never, None, &|_| {
        panic!("nearest_harness must not be called when HarnessProbe::Skip")
    })
    .unwrap();
    assert_eq!(skipped.actor.name, "georg");

    // Cancellation attached to settings.git flows into nearest_harness Env.
    let env_cancel = Arc::new(Cancel::new().unwrap());
    let mut cancelled_settings = pty_detached;
    cancelled_settings.git = cancelled_settings
        .git
        .tighten_limits(Deadline::Never, Some(&env_cancel));
    let cancel_err = derive_board_actor(
        &cancelled_settings,
        allow_opts,
        Deadline::Never,
        None,
        &|env| {
            assert!(env.cancellation().is_some());
            env_cancel.cancel();
            env.check_cancel()?;
            Ok(None)
        },
    )
    .unwrap_err();
    assert_eq!(cancel_err, Error::Cancelled);
}

#[test]
fn agent_project_discovery_honors_secondary_cancel_and_surfaces_timeout() {
    let tmp = tempfile::tempdir().unwrap();
    let replica = ReplicaId::parse("deadbeef").unwrap();
    let mut opts = default_opts(replica);
    opts.terminal = TerminalPresence::Headless;

    // Explicit Cancel parameter flows into best-effort git project discovery EVEN when
    // settings.git already carries a distinct primary Cancel handle.
    let git_bin = tmp.path().join("slow_git_bin");
    std::fs::create_dir_all(&git_bin).unwrap();
    let git_started = tmp.path().join("git_started");
    beadroll_test_support::executable(
        git_bin.join("git"),
        format!(
            "#!/bin/sh\n: > {}\nkill -STOP $$\n",
            beadroll_test_support::shell_quoted(&git_started)
        ),
    );
    let mut slow_git_settings = settings_with(
        tmp.path(),
        &[("PATH", git_bin.to_str().unwrap()), ("CLAUDECODE", "1")],
    );
    let primary_cancel = Arc::new(Cancel::new().unwrap());
    slow_git_settings.git = slow_git_settings
        .git
        .tighten_limits(Deadline::Never, Some(&primary_cancel));
    let secondary_cancel = Arc::new(Cancel::new().unwrap());
    let (proj_res, ()) = alongside(
        || {
            derive_board_actor(
                &slow_git_settings,
                opts,
                Deadline::after(Duration::from_secs(15)),
                Some(&secondary_cancel),
                &|_| Ok(None),
            )
        },
        |finished| {
            wait_until("stub git to start", Duration::from_secs(5), || {
                finished() || git_started.exists()
            });
            secondary_cancel.cancel();
        },
    );
    assert_eq!(proj_res, Err(Error::Cancelled));

    // Agent project lookup timeout MUST return Error::Timeout instead of silently mutating
    // the agent's handle to <agent>-<store_replica>.
    let timeout_res = derive_board_actor(
        &slow_git_settings,
        opts,
        Deadline::after(Duration::from_millis(80)),
        None,
        &|_| Ok(None),
    );
    assert_eq!(timeout_res, Err(Error::Timeout));

    // Detached settings MUST bypass git completely (Checkout::detached) without spawning git.
    let detached_slow = slow_git_settings.detached().unwrap();
    let detached_id = derive_board_actor(
        &detached_slow,
        opts,
        Deadline::after(Duration::from_millis(80)),
        None,
        &|_| Ok(None),
    )
    .unwrap();
    assert_eq!(detached_id.actor.name, "claude-deadbeef");
}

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

    // A timed-out optional ps probe must not discard BEAD_PROJECT already configured for the write.
    let project_only = settings_with(tmp.path(), &[("BEAD_PROJECT", "DealSafe")]);
    let deadline = Deadline::after(Duration::from_millis(20));
    let timed_out_ps = derive_board_actor(&project_only, write_opts, deadline, None, &|env| {
        let _ = env.sleep_for(Duration::from_millis(50));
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
