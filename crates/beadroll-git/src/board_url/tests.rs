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
    let target = real_root.join("space repo.git");
    init_bare(&target);
    let work = real_root.join("real-work");
    std::fs::create_dir_all(&work).unwrap();
    let symlink_cwd = real_root.join("link-work");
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

    // Subsequent pinned verification succeeds and RAII guard left no probe remote behind.
    let pinned = verify_detached_endpoint(
        &env,
        &probe,
        OsStr::new(&verified.remote),
        EndpointCheck::Pinned {
            expected_endpoint: &verified.endpoint,
        },
        None,
    )
    .unwrap();
    assert_eq!(pinned.endpoint, verified.endpoint);
    let cfg = std::fs::read_to_string(probe.join("config")).unwrap();
    assert!(
        !cfg.contains("bead-probe-"),
        "RAII guard must clean up config: {cfg}"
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
}

#[test]
fn insteadof_rewriting_to_helper_credentials_or_relative_local_path_is_rejected() {
    let root = tempfile::tempdir().unwrap();
    let real_root = root.path().canonicalize().unwrap();
    let probe = real_root.join("probe.git");
    init_bare(&probe);

    for (name, rewrite) in [
        ("helper", "ext::sh -c evil "),
        ("creds", "https://user:secret@evil.example/"),
        ("relative", "../relative-evil/"),
    ] {
        let cfg = real_root.join(format!("{name}.gitconfig"));
        std::fs::write(
            &cfg,
            format!("[url \"{rewrite}\"]\n\tinsteadOf = https://alias.example/\n"),
        )
        .unwrap();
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
    }

    // Cancelled detached env propagates EndpointError::Git(Error::Cancelled).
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
}
