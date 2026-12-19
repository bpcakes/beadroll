use std::ffi::OsStr;
use std::sync::Arc;

use super::{detached_env, init_bare, verify_detached_endpoint};
use crate::board_env::SshDefault;
use crate::board_url::{EndpointCheck, EndpointError};
use crate::error::Error;

#[test]
fn include_if_core_ssh_command_empty_ssh_and_protocol_policies_are_preserved() {
    let root = tempfile::tempdir().unwrap();
    let real_root = root.path().canonicalize().unwrap();
    let boards_dir = real_root.join(".boards");
    let probe = boards_dir.join("store-1").join("sync.git");
    let target = real_root.join("target.git");
    init_bare(&probe);
    init_bare(&target);

    let included = real_root.join("boards.gitconfig");
    std::fs::write(
        &included,
        "[core]\n\tsshCommand = ssh -i /custom/board_key\n[protocol \"file\"]\n\tallow = never\n",
    )
    .unwrap();
    let global = real_root.join("global.gitconfig");
    std::fs::write(
        &global,
        format!(
            "[includeIf \"gitdir:{}/\"]\n\tpath = {}\n",
            boards_dir.display(),
            included.display()
        ),
    )
    .unwrap();
    let env = detached_env(
        &real_root,
        &[("GIT_CONFIG_GLOBAL", global.to_str().unwrap())],
    );
    let verified = verify_detached_endpoint(
        &env,
        &probe,
        OsStr::new("ssh://git@example.com/org/board.git"),
        EndpointCheck::Initial {
            caller_cwd: &real_root,
        },
        None,
    )
    .unwrap();
    assert_eq!(verified.ssh_default, SshDefault::PreserveConfig);
    assert_eq!(verified.env.var("GIT_SSH_COMMAND"), None);
    // Without a non-board `always` rule, GIT_ALLOW_PROTOCOL stays unset so Git enforces natively.
    assert_eq!(verified.env.var("GIT_ALLOW_PROTOCOL"), None);
    let denied = verified
        .env
        .git(["ls-remote", "--", target.to_str().unwrap()])
        .run()
        .unwrap();
    assert!(!denied.success());
    assert!(String::from_utf8_lossy(&denied.stderr).contains("not allowed"));
    verified.finish().unwrap();

    // Ambient GIT_ALLOW_PROTOCOL is still intersected with board protocols.
    let ambient_env = detached_env(
        &real_root,
        &[
            ("GIT_CONFIG_GLOBAL", global.to_str().unwrap()),
            ("GIT_ALLOW_PROTOCOL", "ext:https:ssh"),
        ],
    );
    let ambient = verify_detached_endpoint(
        &ambient_env,
        &probe,
        OsStr::new("ssh://git@example.com/org/board.git"),
        EndpointCheck::Initial {
            caller_cwd: &real_root,
        },
        None,
    )
    .unwrap();
    assert_eq!(
        ambient.env.var("GIT_ALLOW_PROTOCOL"),
        Some(OsStr::new("https:ssh"))
    );
    ambient.finish().unwrap();

    // Explicitly empty core.sshCommand is preserved instead of injecting DEFAULT_SSH_COMMAND.
    let empty_ssh_cfg = real_root.join("empty-ssh.gitconfig");
    std::fs::write(&empty_ssh_cfg, "[core]\n\tsshCommand =\n").unwrap();
    let empty_ssh_env = detached_env(
        &real_root,
        &[("GIT_CONFIG_GLOBAL", empty_ssh_cfg.to_str().unwrap())],
    );
    let empty_ssh = verify_detached_endpoint(
        &empty_ssh_env,
        &probe,
        OsStr::new("ssh://git@example.com/org/board.git"),
        EndpointCheck::Initial {
            caller_cwd: &real_root,
        },
        None,
    )
    .unwrap();
    assert_eq!(empty_ssh.ssh_default, SshDefault::PreserveConfig);
    assert_eq!(empty_ssh.env.var("GIT_SSH_COMMAND"), None);
    empty_ssh.finish().unwrap();
}

fn seed_abandoned_probe(probe: &std::path::Path) {
    let seed = crate::testing::clean_env(
        Some(probe),
        probe,
        &[("GIT_DIR", &probe.as_os_str().to_owned())],
    );
    seed.git([
        "config",
        "--local",
        "remote.bead-probe-0000000000000001.url",
        "https://old.example/org/board.git",
    ])
    .check()
    .unwrap();
    assert!(
        std::fs::read_to_string(probe.join("config"))
            .unwrap()
            .contains("bead-probe-0000000000000001")
    );
}

#[test]
fn hasconfig_remote_url_sweeps_abandoned_probes_and_honors_ssh_override() {
    let root = tempfile::tempdir().unwrap();
    let real_root = root.path().canonicalize().unwrap();
    let probe = real_root.join("probe.git");
    init_bare(&probe);

    seed_abandoned_probe(&probe);

    let old_inc = real_root.join("old.gitconfig");
    std::fs::write(&old_inc, "[core]\n\tsshCommand = ssh -i /stale_key\n").unwrap();
    let corp_inc = real_root.join("corp.gitconfig");
    std::fs::write(
        &corp_inc,
        "[core]\n\tsshCommand = ssh -i /from_hasconfig\n[beadtest]\n\tmatched = yes\n",
    )
    .unwrap();
    let global = real_root.join("hascfg-global.gitconfig");
    std::fs::write(
        &global,
        format!(
            "[includeIf \"hasconfig:remote.*.url:https://old.example/**\"]\n\tpath = {}\n\
             [includeIf \"hasconfig:remote.*.url:https://corp.example/**\"]\n\tpath = {}\n",
            old_inc.display(),
            corp_inc.display()
        ),
    )
    .unwrap();
    let env = detached_env(
        &real_root,
        &[("GIT_CONFIG_GLOBAL", global.to_str().unwrap())],
    );

    // Stale probe is swept before policy evaluation so old.example's SSH key does not leak.
    let other = verify_detached_endpoint(
        &env,
        &probe,
        OsStr::new("https://other.example/org/board.git"),
        EndpointCheck::Initial {
            caller_cwd: &real_root,
        },
        None,
    )
    .unwrap();
    assert_eq!(other.ssh_default, SshDefault::Inject);
    assert_eq!(other.remote_name(), "bead-probe-a0b1c2d3e4f50617");
    assert!(
        !other
            .env
            .git(["remote", "get-url", "bead-probe-0000000000000001"])
            .run()
            .unwrap()
            .success()
    );
    other.finish().unwrap();
    assert!(
        !std::fs::read_to_string(probe.join("config"))
            .unwrap()
            .contains("bead-probe-")
    );

    // Active probe keeps corp.example's hasconfig alive until finish(), and ssh_override wins.
    let live = verify_detached_endpoint(
        &env,
        &probe,
        OsStr::new("https://corp.example/org/board.git"),
        EndpointCheck::Initial {
            caller_cwd: &real_root,
        },
        None,
    )
    .unwrap();
    assert_eq!(live.ssh_default, SshDefault::PreserveConfig);
    assert_eq!(
        live.env
            .git(["config", "beadtest.matched"])
            .check()
            .unwrap()
            .stdout_text(),
        "yes"
    );
    live.finish().unwrap();

    let with_override = verify_detached_endpoint(
        &env,
        &probe,
        OsStr::new("https://corp.example/org/board.git"),
        EndpointCheck::Initial {
            caller_cwd: &real_root,
        },
        Some(OsStr::new("ssh -i /explicit_override")),
    )
    .unwrap();
    assert_eq!(
        with_override.env.var("GIT_SSH_COMMAND"),
        Some(OsStr::new("ssh -i /explicit_override"))
    );
    with_override.finish().unwrap();
}

#[test]
fn insteadof_rewriting_to_helper_credentials_cr_or_relative_local_path_is_rejected() {
    let root = tempfile::tempdir().unwrap();
    let real_root = root.path().canonicalize().unwrap();
    let probe = real_root.join("probe.git");
    init_bare(&probe);

    for (name, rewrite) in [
        ("helper", "ext::sh -c evil "),
        ("creds", "https://user:secret@evil.example/"),
        ("relative", "../relative-evil/"),
        ("cr", "https://evil.example/org/board.git\r"),
    ] {
        let cfg = real_root.join(format!("{name}.gitconfig"));
        let content = if name == "cr" {
            "[url \"https://evil.example/org/board.git\r\"]\n\tinsteadOf = https://alias.example/org/board.git\n"
                .to_owned()
        } else {
            format!("[url \"{rewrite}\"]\n\tinsteadOf = https://alias.example/\n")
        };
        std::fs::write(&cfg, content).unwrap();
        let env = detached_env(&real_root, &[("GIT_CONFIG_GLOBAL", cfg.to_str().unwrap())]);
        let err = verify_detached_endpoint(
            &env,
            &probe,
            OsStr::new("https://alias.example/org/board.git"),
            EndpointCheck::Initial {
                caller_cwd: &real_root,
            },
            None,
        )
        .unwrap_err();
        assert!(matches!(err, EndpointError::Rejected(_)), "{name}: {err:?}");
        assert!(!err.to_string().contains("secret"), "{name}: {err}");
        assert!(
            !std::fs::read_to_string(probe.join("config"))
                .unwrap()
                .contains("bead-probe-")
        );
    }
}

#[test]
fn pinned_checks_block_git_suffix_fallback_symlink_swap_and_network_drift() {
    let root = tempfile::tempdir().unwrap();
    let real_root = root.path().canonicalize().unwrap();
    let probe = real_root.join("probe.git");
    let team = real_root.join("team");
    let team_dot_git = real_root.join("team.git");
    let repo_b = real_root.join("b.git");
    init_bare(&probe);
    init_bare(&team);
    init_bare(&team_dot_git);
    init_bare(&repo_b);
    let env = detached_env(&real_root, &[]);
    let assert_team_rejected = |needle: &str| {
        let err = verify_detached_endpoint(
            &env,
            &probe,
            team.as_os_str(),
            EndpointCheck::Pinned {
                expected_endpoint: team.to_str().unwrap(),
            },
            None,
        )
        .unwrap_err();
        assert!(
            matches!(err, EndpointError::Rejected(ref msg) if msg.contains(needle)),
            "expected {needle:?} in {err:?}"
        );
    };

    // Deleting /team when /team.git exists must reject rather than falling back to /team.git.
    std::fs::remove_dir_all(&team).unwrap();
    assert_team_rejected("does not exist");

    // Replacing /team with a non-repo directory must also reject before Git falls back to /team.git.
    std::fs::create_dir(&team).unwrap();
    assert_team_rejected("not a Git repository");

    // A bare repo with corrupt/empty HEAD or FIFO HEAD must reject immediately without blocking.
    std::fs::remove_dir(&team).unwrap();
    init_bare(&team);
    std::fs::write(team.join("HEAD"), b"").unwrap();
    assert_team_rejected("not a Git repository");

    std::fs::remove_file(team.join("HEAD")).unwrap();
    assert!(
        std::process::Command::new("mkfifo")
            .arg(team.join("HEAD"))
            .status()
            .unwrap()
            .success()
    );
    assert_team_rejected("not a Git repository");

    // Swapping /team to a symlink pointing at repo_b reports rebind, not insteadOf.
    std::fs::remove_dir_all(&team).unwrap();
    std::os::unix::fs::symlink(&repo_b, &team).unwrap();
    assert_team_rejected("bead board rebind");

    // Even when the pin names the new target, the local remote must itself stay canonical.
    let moved = verify_detached_endpoint(
        &env,
        &probe,
        team.as_os_str(),
        EndpointCheck::Pinned {
            expected_endpoint: repo_b.to_str().unwrap(),
        },
        None,
    )
    .unwrap_err();
    assert!(
        matches!(moved, EndpointError::Rejected(ref msg) if msg.contains("bead board rebind") && !msg.contains("insteadOf")),
        "{moved:?}"
    );

    // Pinned network endpoint drift also directs to rebind.
    let net_err = verify_detached_endpoint(
        &env,
        &probe,
        OsStr::new("https://new.example/org/board.git"),
        EndpointCheck::Pinned {
            expected_endpoint: "https://old.example/org/board.git",
        },
        None,
    )
    .unwrap_err();
    assert!(
        matches!(net_err, EndpointError::Rejected(ref msg) if msg.contains("bead board rebind")),
        "{net_err:?}"
    );
}

#[test]
fn cancellation_before_and_during_probe_install_returns_cancelled_and_cleans_up() {
    let root = tempfile::tempdir().unwrap();
    let real_root = root.path().canonicalize().unwrap();
    let probe = real_root.join("probe.git");
    init_bare(&probe);

    // Pre-cancelled env returns Cancelled without touching config.
    let cancel = Arc::new(crate::Cancel::new().unwrap());
    cancel.cancel();
    let cancelled = detached_env(&real_root, &[]).with_deadline(crate::Deadline::Never, cancel);
    let err = verify_detached_endpoint(
        &cancelled,
        &probe,
        OsStr::new("https://example.com/org/board.git"),
        EndpointCheck::Initial {
            caller_cwd: &real_root,
        },
        None,
    )
    .unwrap_err();
    assert_eq!(err, EndpointError::Git(Error::Cancelled));

    // Cancellation during the local probe write finishes cleanly, removes the probe, and reports Cancelled.
    let bin = real_root.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let wrote = real_root.join("wrote");
    let release = real_root.join("release.fifo");
    assert!(
        std::process::Command::new("mkfifo")
            .arg(&release)
            .status()
            .unwrap()
            .success()
    );
    let script = format!(
        "#!/bin/sh\n{} \"$@\"\nrc=$?\nif [ \"$1\" = config ] && [ \"$2\" = --local ] && [ \"$3\" = -- ]; then\n  : > {}\n  read _ < {}\nfi\nexit $rc\n",
        beadroll_test_support::shell_quoted(beadroll_test_support::git_on_path()),
        beadroll_test_support::shell_quoted(&wrote),
        beadroll_test_support::shell_quoted(&release),
    );
    beadroll_test_support::executable(bin.join("git"), script);
    let path_var = std::env::join_paths([bin.as_path()]).unwrap();
    let live_cancel = Arc::new(crate::Cancel::new().unwrap());
    let shim_env = detached_env(&real_root, &[("PATH", path_var.to_str().unwrap())])
        .with_deadline(crate::Deadline::Never, Arc::clone(&live_cancel));
    let probe_bg = probe.clone();
    let root_bg = real_root;
    let handle = std::thread::spawn(move || {
        verify_detached_endpoint(
            &shim_env,
            &probe_bg,
            OsStr::new("https://example.com/org/board.git"),
            EndpointCheck::Initial {
                caller_cwd: &root_bg,
            },
            None,
        )
    });
    beadroll_test_support::wait_until(
        "git config --local ran",
        std::time::Duration::from_secs(10),
        || wrote.exists(),
    );
    live_cancel.cancel();
    std::fs::write(&release, b"go\n").unwrap();
    assert_eq!(
        handle.join().unwrap().unwrap_err(),
        EndpointError::Git(Error::Cancelled)
    );
    assert!(!probe.join("config.lock").exists());
    assert!(
        !std::fs::read_to_string(probe.join("config"))
            .unwrap()
            .contains("bead-probe-")
    );
}
