use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::path::Path;

use super::*;
use crate::env::DEFAULT_SSH_COMMAND;

fn init_bare(dir: &Path) {
    std::fs::create_dir_all(dir).unwrap();
    let env = crate::testing::clean_env(None, dir, &[]);
    env.git(["init", "--bare", "-q", dir.to_str().unwrap()])
        .check()
        .unwrap();
}

fn detached_env(home: &Path, extra: &[(&str, &str)]) -> Env {
    let mut vars = BTreeMap::from([
        (
            OsString::from("PATH"),
            std::env::var_os("PATH").unwrap_or_default(),
        ),
        (OsString::from("HOME"), home.as_os_str().to_owned()),
        (OsString::from("GIT_CONFIG_NOSYSTEM"), OsString::from("1")),
    ]);
    for (k, v) in extra {
        vars.insert(OsString::from(k), OsString::from(v));
    }
    Env::new(vars, Some(Path::new("/").to_path_buf()), home.to_path_buf()).unwrap()
}

#[test]
fn parse_board_url_enforces_scheme_allowlist_and_rejects_helpers_and_credentials() {
    for valid in [
        "https://github.com/org/board.git",
        "http://127.0.0.1:8080/board.git",
        "ssh://git@github.com/org/board.git",
        "ssh://git@[::1]:2222/org/board.git",
        "git://example.com/org/board.git",
        "git@github.com:org/board.git",
        "git@[::1]:org/board.git",
        "file:///tmp/board%20repo.git",
        "/tmp/board.git",
        "../board.git",
    ] {
        assert!(parse_board_url(OsStr::new(valid)).is_ok(), "{valid}");
    }

    for rejected in [
        "",
        "  https://github.com/org/board.git",
        "https://github.com/org/board.git\n",
        "ext::sh -c id",
        "fd::17/repo",
        "foo::https://github.com/org/board.git",
        "ftp://example.com/board.git",
        "file://localhost/tmp/board.git",
        "file://evil/tmp/board.git",
        "file://",
        "file:///tmp/bad%00path",
        "file:///tmp/bad%ZZpath",
        "https://user:secret@github.com/org/board.git",
        "https://token@github.com/org/board.git",
        "https://github.com/org/board.git?token=secret",
        "ssh://user:secret@github.com/org/board.git",
        "user:secret@github.com:org/board.git",
        "ssh://-oProxyCommand=id@github.com/org/board.git",
        "ssh://git@-oProxyCommand=id/org/board.git",
        "ssh://bad user@github.com/org/board.git",
        "ssh://git@bad host/org/board.git",
        "-oProxyCommand=id@github.com:org/board.git",
        "git@-oProxyCommand=id:org/board.git",
        "bad user@github.com:org/board.git",
        "git@bad host:org/board.git",
        "ssh://github.com",
        "git://git@example.com/org/board.git",
        "ssh://%2doProxyCommand=id@github.com/org/board.git",
        "ssh://git@%2doProxyCommand=id/org/board.git",
        "ssh://git@host%20name/org/board.git",
        "ssh://git@host%0aname/org/board.git",
        "ssh://git@host%3a22/org/board.git",
        "ssh://git@host%2fdir/org/board.git",
        "git://%2dhost/org/board.git",
        "ssh://a@b@github.com/org/board.git",
        "ssh://git@[::1/org/board.git",
        "ssh://git@host]/org/board.git",
        "git@host]name:org/board.git",
        "git@a@b:org/board.git",
        "git@%2dhost:org/board.git",
        "SSH://git@github.com/org/board.git",
        "HTTPS://github.com/org/board.git",
        "FILE:///tmp/board.git",
        "GIT://example.com/org/board.git",
    ] {
        let err = parse_board_url(OsStr::new(rejected)).unwrap_err();
        assert!(
            matches!(err, EndpointError::Rejected(_)),
            "{rejected}: {err:?}"
        );
        assert!(
            !err.to_string().contains("secret"),
            "rejected error must not leak credentials: {err}"
        );
    }
}

#[test]
fn relative_local_join_under_symlinked_cwd_and_file_url_percent_decoding_canonicalize() {
    let root = tempfile::tempdir().unwrap();
    let real_root = root.path().canonicalize().unwrap();
    let actual_parent = real_root.join("actual-parent");
    let other_parent = real_root.join("other-parent");
    std::fs::create_dir_all(&other_parent).unwrap();
    let target = actual_parent.join("space repo.git");
    init_bare(&target);
    let work = actual_parent.join("real-work");
    std::fs::create_dir_all(&work).unwrap();
    let symlink_cwd = other_parent.join("link-work");
    std::os::unix::fs::symlink(&work, &symlink_cwd).unwrap();
    let probe = real_root.join("probe.git");
    init_bare(&probe);
    let env = detached_env(&real_root, &[]);

    let verified = verify_detached_endpoint(
        &env,
        &probe,
        OsStr::new("../space repo.git"),
        EndpointCheck::Initial {
            caller_cwd: &symlink_cwd,
        },
        None,
    )
    .unwrap();
    assert_eq!(verified.remote, target.to_str().unwrap());
    assert_eq!(verified.endpoint, target.to_str().unwrap());
    assert_eq!(verified.ssh_default, SshDefault::Inject);
    assert_eq!(
        verified.env.var("GIT_SSH_COMMAND"),
        Some(OsStr::new(DEFAULT_SSH_COMMAND))
    );
    let remote = verified.remote.clone();
    let endpoint = verified.endpoint.clone();
    // Probe remote remains live until finish()/drop so transport can address it by name.
    assert!(
        verified
            .env
            .git(["ls-remote", verified.remote_name()])
            .run()
            .unwrap()
            .success()
    );
    verified.finish().unwrap();
    let cfg = std::fs::read_to_string(probe.join("config")).unwrap();
    assert!(
        !cfg.contains("bead-probe-"),
        "finish() must clean up probe remote: {cfg}"
    );

    // Non-existent intermediate component before `..` must be rejected under MustExist.
    let dotdot_err = verify_detached_endpoint(
        &env,
        &probe,
        OsStr::new("../space repo.git/missing/.."),
        EndpointCheck::Initial {
            caller_cwd: &symlink_cwd,
        },
        None,
    )
    .unwrap_err();
    assert!(matches!(dotdot_err, EndpointError::Rejected(_)));

    // Subsequent pinned verification succeeds and Drop cleans up the probe remote.
    let pinned = verify_detached_endpoint(
        &env,
        &probe,
        OsStr::new(&remote),
        EndpointCheck::Pinned {
            expected_endpoint: &endpoint,
        },
        None,
    )
    .unwrap();
    assert_eq!(pinned.endpoint, endpoint);
    drop(pinned);
    let cfg = std::fs::read_to_string(probe.join("config")).unwrap();
    assert!(
        !cfg.contains("bead-probe-"),
        "Drop must clean up probe remote: {cfg}"
    );

    // file:/// URL with percent-encoded space resolves symlink and re-encodes canonically.
    let link_target = real_root.join("link space.git");
    std::os::unix::fs::symlink(&target, &link_target).unwrap();
    let file_url = format!(
        "file://{}",
        encode_file_url_path(link_target.to_str().unwrap())
    );
    let verified_file = verify_detached_endpoint(
        &env,
        &probe,
        OsStr::new(&file_url),
        EndpointCheck::Initial {
            caller_cwd: &symlink_cwd,
        },
        None,
    )
    .unwrap();
    let expected_file = format!("file://{}", encode_file_url_path(target.to_str().unwrap()));
    assert_eq!(verified_file.remote, expected_file);
    assert_eq!(verified_file.endpoint, expected_file);
    verified_file.finish().unwrap();
}

#[test]
fn local_path_insteadof_hijack_and_push_instead_of_split_are_rejected() {
    let root = tempfile::tempdir().unwrap();
    let real_root = root.path().canonicalize().unwrap();
    let target = real_root.join("board.git");
    let evil = real_root.join("evil.git");
    init_bare(&target);
    init_bare(&evil);
    let probe = real_root.join("probe.git");
    init_bare(&probe);

    let hijack_cfg = real_root.join("hijack.gitconfig");
    std::fs::write(
        &hijack_cfg,
        format!(
            "[url \"{}\"]\n\tinsteadOf = {}\n",
            evil.display(),
            target.display()
        ),
    )
    .unwrap();
    let hijack_env = detached_env(
        &real_root,
        &[("GIT_CONFIG_GLOBAL", hijack_cfg.to_str().unwrap())],
    );
    let err = verify_detached_endpoint(
        &hijack_env,
        &probe,
        target.as_os_str(),
        EndpointCheck::Initial {
            caller_cwd: &real_root,
        },
        None,
    )
    .unwrap_err();
    assert!(
        matches!(err, EndpointError::Rejected(ref msg) if msg.contains("insteadOf")),
        "{err:?}"
    );

    let split_cfg = real_root.join("split.gitconfig");
    std::fs::write(
        &split_cfg,
        "[url \"ssh://git@push.example/\"]\n\tpushInsteadOf = https://fetch.example/\n",
    )
    .unwrap();
    let split_env = detached_env(
        &real_root,
        &[("GIT_CONFIG_GLOBAL", split_cfg.to_str().unwrap())],
    );
    let err = verify_detached_endpoint(
        &split_env,
        &probe,
        OsStr::new("https://fetch.example/org/board.git"),
        EndpointCheck::Initial {
            caller_cwd: &real_root,
        },
        None,
    )
    .unwrap_err();
    assert!(
        matches!(err, EndpointError::Rejected(ref msg) if msg.contains("pushInsteadOf")),
        "{err:?}"
    );
}

#[test]
fn include_if_core_ssh_command_and_protocol_file_never_are_preserved() {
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
    assert_eq!(
        verified.env.var("GIT_ALLOW_PROTOCOL"),
        Some(OsStr::new("git:http:https:ssh"))
    );
    // Confirm the resulting env still denies file:// transport as protocol.file.allow=never required.
    let denied = verified
        .env
        .git(["ls-remote", "--", target.to_str().unwrap()])
        .run()
        .unwrap();
    assert!(!denied.success());
    assert!(
        String::from_utf8_lossy(&denied.stderr).contains("not allowed"),
        "{denied:?}"
    );
    verified.finish().unwrap();
}

#[test]
fn hasconfig_remote_url_stays_active_while_verified_and_ssh_override_wins() {
    let root = tempfile::tempdir().unwrap();
    let real_root = root.path().canonicalize().unwrap();
    let probe = real_root.join("probe.git");
    init_bare(&probe);

    let hascfg_inc = real_root.join("hascfg.gitconfig");
    std::fs::write(
        &hascfg_inc,
        "[core]\n\tsshCommand = ssh -i /from_hasconfig\n[beadtest]\n\tmatched = yes\n",
    )
    .unwrap();
    let hascfg_global = real_root.join("hascfg-global.gitconfig");
    std::fs::write(
        &hascfg_global,
        format!(
            "[includeIf \"hasconfig:remote.*.url:https://corp.example/**\"]\n\tpath = {}\n",
            hascfg_inc.display()
        ),
    )
    .unwrap();
    let hascfg_env = detached_env(
        &real_root,
        &[("GIT_CONFIG_GLOBAL", hascfg_global.to_str().unwrap())],
    );
    let live = verify_detached_endpoint(
        &hascfg_env,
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
        &hascfg_env,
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
        let probe_cfg = std::fs::read_to_string(probe.join("config")).unwrap();
        assert!(
            !probe_cfg.contains("bead-probe-"),
            "{name}: error must clean up probe remote: {probe_cfg}"
        );
    }
}

#[test]
fn pinned_mismatch_and_symlink_swap_direct_to_rebind_and_cancelled_env_leaves_no_probe() {
    let root = tempfile::tempdir().unwrap();
    let real_root = root.path().canonicalize().unwrap();
    let probe = real_root.join("probe.git");
    let repo_a = real_root.join("a.git");
    let repo_b = real_root.join("b.git");
    init_bare(&probe);
    init_bare(&repo_a);
    init_bare(&repo_b);
    let env = detached_env(&real_root, &[]);

    // Replace pinned local path with a symlink to repo_b: must report rebind, not insteadOf.
    std::fs::remove_dir_all(&repo_a).unwrap();
    std::os::unix::fs::symlink(&repo_b, &repo_a).unwrap();
    let swap_err = verify_detached_endpoint(
        &env,
        &probe,
        repo_a.as_os_str(),
        EndpointCheck::Pinned {
            expected_endpoint: repo_a.to_str().unwrap(),
        },
        None,
    )
    .unwrap_err();
    assert!(
        matches!(swap_err, EndpointError::Rejected(ref msg) if msg.contains("bead board rebind")),
        "{swap_err:?}"
    );
    assert!(
        !std::fs::read_to_string(probe.join("config"))
            .unwrap()
            .contains("bead-probe-")
    );

    // Cancelled detached env propagates EndpointError::Git(Error::Cancelled) without writing config.
    let cancel = std::sync::Arc::new(crate::Cancel::new().unwrap());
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
    assert!(!probe.join("config.lock").exists());
    assert!(
        !std::fs::read_to_string(probe.join("config"))
            .unwrap()
            .contains("bead-probe-")
    );
}
