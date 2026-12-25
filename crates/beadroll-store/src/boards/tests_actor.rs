use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use beadroll_core::id::ReplicaId;
use beadroll_git::{Cancel, Deadline};
use beadroll_test_support::{alongside, wait_until};

use super::*;
use crate::actor::detect_actor;
use crate::error::Error;
use crate::settings::Settings;

pub(super) fn settings_with(home: &Path, vars: &[(&str, &str)]) -> Settings {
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

pub(super) fn default_opts(replica: ReplicaId) -> BoardActorOptions<'static> {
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

pub(super) fn identity(
    settings: &Settings,
    opts: BoardActorOptions<'_>,
) -> Result<BoardIdentity, Error> {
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
