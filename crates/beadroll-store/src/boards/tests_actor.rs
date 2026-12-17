use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use beadroll_core::id::ReplicaId;
use beadroll_git::{Cancel, Deadline};
use beadroll_test_support::{alongside, wait_until};

use super::*;
use crate::actor::{detect_actor, nearest_harness_bounded, run_ps_bounded};
use crate::error::Error;
use crate::settings::Settings;

fn settings_with(cwd: &Path, home: &Path, vars: &[(&str, &str)]) -> Settings {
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
        Some(cwd.to_path_buf()),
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

#[test]
fn bead_agent_human_rejected_strictly_on_boards_while_format1_detect_actor_unchanged() {
    let tmp = tempfile::tempdir().unwrap();
    let replica = ReplicaId::parse("12345678").unwrap();
    let s = settings_with(tmp.path(), tmp.path(), &[("BEAD_AGENT", "human")]);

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
        let err = derive_board_actor(&s, opts, Deadline::Never, None, &|_| Ok(None)).unwrap_err();
        assert!(matches!(err, Error::Config(_)), "{err:?}");
        assert!(!err.to_string().contains("--as"), "{err}");
    }

    // Mixed-case BEAD_AGENT is slugified on reads but rejected on writes.
    let mixed_agent = settings_with(tmp.path(), tmp.path(), &[("BEAD_AGENT", "Codex")]);
    let mut read_opts = default_opts(replica);
    read_opts.mode = BoardIdentityMode::Read;
    let read_id = derive_board_actor(&mixed_agent, read_opts, Deadline::Never, None, &|_| {
        Ok(None)
    })
    .unwrap();
    assert_eq!(read_id.actor.agent.as_deref(), Some("codex"));
    assert!(
        derive_board_actor(
            &mixed_agent,
            default_opts(replica),
            Deadline::Never,
            None,
            &|_| Ok(None)
        )
        .is_err()
    );
}

#[test]
fn handle_precedence_read_vs_write_validation_and_headless_human_guard() {
    let tmp = tempfile::tempdir().unwrap();
    let replica = ReplicaId::parse("12345678").unwrap();

    // Precedence: --as > --actor > BEAD_ACTOR.
    let s = settings_with(
        tmp.path(),
        tmp.path(),
        &[("BEAD_ACTOR", "env_user"), ("USER", "oslogin")],
    );
    let mut opts = default_opts(replica);
    opts.as_handle = Some(OsStr::new("as_user"));
    opts.actor_flag = Some(OsStr::new("flag_user"));
    // Explicit handles skip nearest_harness ps probing.
    let id = derive_board_actor(&s, opts, Deadline::Never, None, &|_| {
        panic!("nearest_harness must not run when an explicit handle is provided")
    })
    .unwrap();
    assert_eq!(id.actor.name, "as_user");
    assert_eq!(id.caller.key(), "handle:as_user");

    opts.as_handle = None;
    let id = derive_board_actor(&s, opts, Deadline::Never, None, &|_| Ok(None)).unwrap();
    assert_eq!(id.actor.name, "flag_user");

    // Empty explicit --as "" or --actor "" MUST fail instead of falling through to BEAD_ACTOR.
    opts.as_handle = Some(OsStr::new(""));
    assert!(derive_board_actor(&s, opts, Deadline::Never, None, &|_| Ok(None)).is_err());
    opts.as_handle = None;
    opts.actor_flag = Some(OsStr::new(""));
    assert!(derive_board_actor(&s, opts, Deadline::Never, None, &|_| Ok(None)).is_err());

    // Mixed-case Format 1 BEAD_ACTOR: rejected on Write with --as hint, slugified on Read.
    let mixed = settings_with(tmp.path(), tmp.path(), &[("BEAD_ACTOR", "Georg Seibt")]);
    let write_err = derive_board_actor(
        &mixed,
        default_opts(replica),
        Deadline::Never,
        None,
        &|_| Ok(None),
    )
    .unwrap_err();
    assert!(write_err.to_string().contains("--as"), "{write_err}");

    let mut read_opts = default_opts(replica);
    read_opts.mode = BoardIdentityMode::Read;
    let read_id =
        derive_board_actor(&mixed, read_opts, Deadline::Never, None, &|_| Ok(None)).unwrap();
    assert_eq!(read_id.actor.name, "georg-seibt");

    // Reserved "all" rejected on both read and write.
    let all_env = settings_with(tmp.path(), tmp.path(), &[("BEAD_ACTOR", "all")]);
    assert!(derive_board_actor(&all_env, read_opts, Deadline::Never, None, &|_| Ok(None)).is_err());
    assert!(
        derive_board_actor(
            &all_env,
            default_opts(replica),
            Deadline::Never,
            None,
            &|_| Ok(None)
        )
        .is_err()
    );

    // Human defaults: per-board handle > machine handle > slugified os_login.
    let human_env = settings_with(tmp.path(), tmp.path(), &[("USER", "Georg_Local")]);
    let mut h_opts = default_opts(replica);
    h_opts.board_handle = Some("board_boss");
    h_opts.machine_handle = Some("machine_boss");
    let h1 = derive_board_actor(&human_env, h_opts, Deadline::Never, None, &|_| Ok(None)).unwrap();
    assert_eq!(h1.actor.name, "board_boss");

    h_opts.board_handle = None;
    let h2 = derive_board_actor(&human_env, h_opts, Deadline::Never, None, &|_| Ok(None)).unwrap();
    assert_eq!(h2.actor.name, "machine_boss");

    h_opts.machine_handle = None;
    let h3 = derive_board_actor(&human_env, h_opts, Deadline::Never, None, &|_| Ok(None)).unwrap();
    assert_eq!(h3.actor.name, "georg_local");

    // Headless human writers rejected without explicit override or BEAD_AGENT; headless reads allowed.
    let mut headless_write = h_opts;
    headless_write.terminal = TerminalPresence::Headless;
    assert!(
        derive_board_actor(&human_env, headless_write, Deadline::Never, None, &|_| Ok(
            None
        ))
        .is_err()
    );
    let mut headless_read = headless_write;
    headless_read.mode = BoardIdentityMode::Read;
    let hr = derive_board_actor(&human_env, headless_read, Deadline::Never, None, &|_| {
        Ok(None)
    })
    .unwrap();
    assert_eq!(hr.actor.name, "georg_local");
}

#[test]
fn agents_never_use_human_registry_handles_and_probe_nearest_harness_outside_hook() {
    let tmp = tempfile::tempdir().unwrap();
    let replica = ReplicaId::parse("deadbeef").unwrap();

    // Ephemeral Claude session with registry handles configured MUST NOT use georg.
    let claude_env = settings_with(
        tmp.path(),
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
    let id = derive_board_actor(&claude_env, opts, Deadline::Never, None, &|_| Ok(None)).unwrap();
    assert_eq!(id.actor.name, "claude-beadroll");
    assert_eq!(id.actor.agent.as_deref(), Some("claude"));
    assert_eq!(id.actor.thread.as_deref(), Some("sess-42"));
    assert_eq!(id.caller.key(), "session:claude:sess-42:claude-beadroll");

    // Outside checkout -> falls back to <agent>-<store_replica>.
    let no_proj_env = settings_with(tmp.path(), tmp.path(), &[("CLAUDECODE", "1")]);
    let detached = no_proj_env.detached().unwrap();
    let id_outside =
        derive_board_actor(&detached, opts, Deadline::Never, None, &|_| Ok(None)).unwrap();
    assert_eq!(id_outside.actor.name, "claude-deadbeef");
    assert_eq!(id_outside.caller.key(), "handle:claude-deadbeef");

    // Undetected harness in a pty: HarnessProbe::Allow probes nearest_harness so it doesn't use georg;
    // HarnessProbe::Skip (hook) skips probing.
    let pty_env = settings_with(tmp.path(), tmp.path(), &[("USER", "georg")]);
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

    // Explicit Cancel parameter also flows into best-effort git project discovery.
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
    let slow_git_settings = settings_with(
        tmp.path(),
        tmp.path(),
        &[("PATH", git_bin.to_str().unwrap()), ("CLAUDECODE", "1")],
    );
    let explicit_cancel = Arc::new(Cancel::new().unwrap());
    let (proj_res, ()) = alongside(
        || {
            derive_board_actor(
                &slow_git_settings,
                opts,
                Deadline::after(Duration::from_secs(15)),
                Some(&explicit_cancel),
                &|_| Ok(None),
            )
        },
        |finished| {
            wait_until("stub git to start", Duration::from_secs(5), || {
                finished() || git_started.exists()
            });
            explicit_cancel.cancel();
        },
    );
    assert_eq!(proj_res, Err(Error::Cancelled));
}

#[test]
fn nearest_harness_bounded_and_run_ps_bounded_honor_cancellation_and_deadlines() {
    // 1. Pre-cancelled walk stops before calling ps.
    let cancel = Cancel::new().unwrap();
    cancel.cancel();
    let err = nearest_harness_bounded(10, Deadline::Never, Some(&cancel), &|_, _, _| {
        panic!("ps must not be called when already cancelled")
    })
    .unwrap_err();
    assert_eq!(err, Error::Cancelled);

    // 2. Expired deadline stops before calling ps.
    let expired = Deadline::At(Instant::now() - Duration::from_secs(1));
    let err = nearest_harness_bounded(10, expired, None, &|_, _, _| {
        panic!("ps must not be called when deadline expired")
    })
    .unwrap_err();
    assert_eq!(err, Error::Timeout);

    // 3. Cancellation mid-walk aborts cleanly.
    let mid_cancel = Cancel::new().unwrap();
    let err = nearest_harness_bounded(10, Deadline::Never, Some(&mid_cancel), &|pid, _, _| {
        if pid == 10 {
            mid_cancel.cancel();
            Ok(Some((0, "20 /bin/zsh\n".to_owned())))
        } else {
            panic!("second step must observe cancellation")
        }
    })
    .unwrap_err();
    assert_eq!(err, Error::Cancelled);

    // 4. Real hung `ps` script is terminated promptly on Cancel.
    let dir = tempfile::tempdir().unwrap();
    let bin = dir.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let started_flag = dir.path().join("started");
    let script = format!(
        "#!/bin/sh\n: > {}\nkill -STOP $$\n",
        beadroll_test_support::shell_quoted(&started_flag)
    );
    beadroll_test_support::executable(bin.join("ps"), script);
    let path_env = OsString::from(bin.as_os_str());
    let live_cancel = Arc::new(Cancel::new().unwrap());
    let (res, ()) = alongside(
        || {
            run_ps_bounded(
                1234,
                Some(path_env.as_os_str()),
                Deadline::after(Duration::from_secs(15)),
                Some(live_cancel.as_ref()),
            )
        },
        |finished| {
            wait_until("stub ps to start", Duration::from_secs(5), || {
                finished() || started_flag.exists()
            });
            live_cancel.cancel();
        },
    );
    assert_eq!(res, Err(Error::Cancelled));

    // 5. Real hung `ps` script times out promptly at short deadline.
    let started = Instant::now();
    let res = run_ps_bounded(
        1234,
        Some(path_env.as_os_str()),
        Deadline::after(Duration::from_millis(80)),
        None,
    );
    assert_eq!(res, Err(Error::Timeout));
    assert!(started.elapsed() < Duration::from_secs(5));

    // 6. Continuously chatty `ps` stdout is terminated promptly when exceeding the 16 KiB cap
    // (or deadline) instead of bypassing deadline.wait_fd on an always-readable pipe.
    let chatty_bin = dir.path().join("chatty_bin");
    std::fs::create_dir_all(&chatty_bin).unwrap();
    beadroll_test_support::executable(
        chatty_bin.join("ps"),
        "#!/bin/sh\nline='0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef'\nwhile true; do printf '%s\\n' \"$line\"; done\n",
    );
    let chatty_started = Instant::now();
    let chatty_res = run_ps_bounded(
        1234,
        Some(chatty_bin.as_os_str()),
        Deadline::after(Duration::from_secs(5)),
        None,
    );
    assert_eq!(chatty_res, Ok(None));
    assert!(chatty_started.elapsed() < Duration::from_secs(3));
}
