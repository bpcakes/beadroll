mod policy;

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::path::Path;

use super::*;
use crate::env::DEFAULT_SSH_COMMAND;

pub(super) fn init_bare(dir: &Path) {
    std::fs::create_dir_all(dir).unwrap();
    let env = crate::testing::clean_env(Some(dir), dir, &[]);
    env.git(["init", "--bare", "-q", dir.to_str().unwrap()])
        .check()
        .unwrap();
}

pub(super) fn detached_env(home: &Path, extra: &[(&str, &str)]) -> Env {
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

fn verify_detached_endpoint(
    detached: &Env,
    git_dir: &Path,
    remote: &OsStr,
    check: EndpointCheck<'_>,
    ssh_override: Option<&OsStr>,
) -> Result<VerifiedEndpoint, EndpointError> {
    super::verify_detached_endpoint(
        detached,
        "a0b1c2d3e4f50617",
        git_dir,
        remote,
        check,
        ssh_override,
    )
}

#[test]
fn invalid_probe_names_leave_the_config_untouched() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("probe.git");
    init_bare(&repo);
    let config = repo.join("config");
    let before = std::fs::read(&config).unwrap();
    let env = detached_env(dir.path(), &[]);
    for nonce in ["", "cfg..*0000000000", "0123456789abcdef0"] {
        let result = super::verify_detached_endpoint(
            &env,
            nonce,
            &repo,
            OsStr::new("ssh://git@example.com/org/board.git"),
            EndpointCheck::Initial {
                caller_cwd: dir.path(),
            },
            None,
        );
        assert!(matches!(result, Err(EndpointError::Rejected(_))));
        assert_eq!(std::fs::read(&config).unwrap(), before);
    }
}

#[test]
fn git_fetch_pack_diag_url_matches_validated_hosts_ports_and_paths() {
    let root = tempfile::tempdir().unwrap();
    let probe = root.path().join("probe.git");
    init_bare(&probe);
    let env = crate::testing::clean_env(
        Some(&probe),
        &probe,
        &[("GIT_DIR", &probe.as_os_str().to_owned())],
    );
    for (url, expected) in [
        (
            "ssh://git@github.com/org/board.git",
            &[
                "Diag: protocol=ssh",
                "Diag: userandhost=git@github.com",
                "Diag: port=NONE",
                "Diag: path=/org/board.git",
            ][..],
        ),
        (
            "ssh://git@[::1]:2222/org/board.git",
            &[
                "Diag: protocol=ssh",
                "Diag: userandhost=git@::1",
                "Diag: port=2222",
                "Diag: path=/org/board.git",
            ],
        ),
        (
            "git@github.com:org/board.git",
            &[
                "Diag: protocol=ssh",
                "Diag: userandhost=git@github.com",
                "Diag: port=NONE",
                "Diag: path=org/board.git",
            ],
        ),
        (
            "git://example.com/org/board.git",
            &[
                "Diag: protocol=git",
                "Diag: hostandport=example.com",
                "Diag: path=/org/board.git",
            ],
        ),
        (
            "file:///tmp/board%20repo.git",
            &[
                "Diag: protocol=file",
                "Diag: hostandport=",
                "Diag: path=/tmp/board repo.git",
            ],
        ),
        (
            "/tmp/board.git",
            &[
                "Diag: protocol=file",
                "Diag: hostandport=",
                "Diag: path=/tmp/board.git",
            ],
        ),
    ] {
        assert!(parse_board_url(OsStr::new(url)).is_ok(), "{url}");
        let out = env
            .git(["fetch-pack", "--diag-url", url])
            .check()
            .unwrap()
            .stdout_text();
        for needle in expected {
            assert!(
                out.lines().any(|line| line == *needle),
                "{url}: missing {needle:?} in:\n{out}"
            );
        }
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
    assert!(
        verified
            .env
            .git(["ls-remote", verified.remote_name()])
            .run()
            .unwrap()
            .success()
    );
    verified.finish().unwrap();
    assert!(
        !std::fs::read_to_string(probe.join("config"))
            .unwrap()
            .contains("bead-probe-")
    );

    // Non-existent intermediate component before `..` must be rejected.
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

    // Pinned verification succeeds and Drop cleans up the probe remote.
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
    assert!(
        !std::fs::read_to_string(probe.join("config"))
            .unwrap()
            .contains("bead-probe-")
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
fn absolute_local_and_file_urls_work_without_absolute_caller_cwd() {
    let root = tempfile::tempdir().unwrap();
    let real_root = root.path().canonicalize().unwrap();
    let target = real_root.join("space repo.git");
    init_bare(&target);
    let probe = real_root.join("probe.git");
    init_bare(&probe);
    let env = detached_env(&real_root, &[]);
    let file_url = format!("file://{}", encode_file_url_path(target.to_str().unwrap()));

    let abs_no_cwd = verify_detached_endpoint(
        &env,
        &probe,
        target.as_os_str(),
        EndpointCheck::Initial {
            caller_cwd: Path::new("."),
        },
        None,
    )
    .unwrap();
    assert_eq!(abs_no_cwd.endpoint, target.to_str().unwrap());
    abs_no_cwd.finish().unwrap();

    let file_no_cwd = verify_detached_endpoint(
        &env,
        &probe,
        OsStr::new(&file_url),
        EndpointCheck::Initial {
            caller_cwd: Path::new("."),
        },
        None,
    )
    .unwrap();
    assert_eq!(file_no_cwd.endpoint, file_url);
    file_no_cwd.finish().unwrap();

    let rel_no_cwd = verify_detached_endpoint(
        &env,
        &probe,
        OsStr::new("../space repo.git"),
        EndpointCheck::Initial {
            caller_cwd: Path::new("."),
        },
        None,
    )
    .unwrap_err();
    assert!(matches!(rel_no_cwd, EndpointError::Rejected(_)));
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
    for check in [
        EndpointCheck::Initial {
            caller_cwd: &real_root,
        },
        EndpointCheck::Pinned {
            expected_endpoint: target.to_str().unwrap(),
        },
    ] {
        let err = verify_detached_endpoint(&hijack_env, &probe, target.as_os_str(), check, None)
            .unwrap_err();
        assert!(
            matches!(err, EndpointError::Rejected(ref msg) if msg.contains("insteadOf")),
            "{check:?}: {err:?}"
        );
    }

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
fn non_bare_and_worktree_gitfile_targets_and_native_protocol_overrides_work() {
    let root = tempfile::tempdir().unwrap();
    let real_root = root.path().canonicalize().unwrap();
    let probe = real_root.join("probe.git");
    init_bare(&probe);

    // Non-bare checkout, linked worktree, and direct worktree `.git` gitfile all validate.
    let work = real_root.join("work");
    std::fs::create_dir_all(&work).unwrap();
    let setup = crate::testing::clean_env(Some(&work), &real_root, &[]);
    setup.git(["init", "-q", "-b", "main"]).check().unwrap();
    setup
        .git(crate::testing::IDENTITY.into_iter().chain([
            "commit",
            "--allow-empty",
            "-q",
            "-m",
            "init",
        ]))
        .check()
        .unwrap();
    let wt = real_root.join("wt");
    setup
        .git(["worktree", "add", "-q", wt.to_str().unwrap()])
        .check()
        .unwrap();
    let env = detached_env(&real_root, &[]);
    for target in [work.as_path(), wt.as_path(), &wt.join(".git")] {
        let verified = verify_detached_endpoint(
            &env,
            &probe,
            target.as_os_str(),
            EndpointCheck::Initial {
                caller_cwd: &real_root,
            },
            None,
        )
        .unwrap();
        assert_eq!(verified.endpoint, target.to_str().unwrap());
        verified.finish().unwrap();
    }

    // protocol.allow=always + protocol.ext.allow=always is capped via Git config without
    // setting GIT_ALLOW_PROTOCOL, keeping native GIT_PROTOCOL_FROM_USER=0 denial on `file`.
    let cfg = real_root.join("wide.gitconfig");
    std::fs::write(
        &cfg,
        "[protocol]\n\tallow = always\n[protocol \"ext\"]\n\tallow = always\n[protocol \"file\"]\n\tallow = user\n",
    )
    .unwrap();
    let capped_env = detached_env(
        &real_root,
        &[
            ("GIT_CONFIG_GLOBAL", cfg.to_str().unwrap()),
            ("GIT_PROTOCOL_FROM_USER", "0"),
        ],
    );
    let verified = verify_detached_endpoint(
        &capped_env,
        &probe,
        OsStr::new("https://example.com/org/board.git"),
        EndpointCheck::Initial {
            caller_cwd: &real_root,
        },
        None,
    )
    .unwrap();
    assert_eq!(verified.env.var("GIT_ALLOW_PROTOCOL"), None);
    let ext_denied = verified
        .env
        .git(["ls-remote", "ext::sh -c echo"])
        .run()
        .unwrap();
    assert!(!ext_denied.success());
    assert!(String::from_utf8_lossy(&ext_denied.stderr).contains("not allowed"));
    let file_denied = verified
        .env
        .git(["ls-remote", "--", probe.to_str().unwrap()])
        .run()
        .unwrap();
    assert!(!file_denied.success());
    assert!(String::from_utf8_lossy(&file_denied.stderr).contains("not allowed"));
    verified.finish().unwrap();
}

#[test]
fn detached_config_distinguishes_bare_flags_from_empty_values_without_transport_resets() {
    let output = Output {
        ended: Ended::Exit(0),
        stdout: b"core.sshcommand\0core.sshcommand\n\0credential.helper\nvalue\ncontinued\0"
            .to_vec(),
        stderr: Vec::new(),
    };
    assert_eq!(
        parse_null_config(&output),
        vec![
            ("core.sshcommand".into(), "true".into()),
            ("core.sshcommand".into(), "".into()),
            ("credential.helper".into(), "value\ncontinued".into()),
        ]
    );
}
