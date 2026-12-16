mod policy;

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::path::Path;

use super::*;
use crate::env::DEFAULT_SSH_COMMAND;

pub(super) fn init_bare(dir: &Path) {
    std::fs::create_dir_all(dir).unwrap();
    let env = crate::testing::clean_env(None, dir, &[]);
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

#[test]
fn git_fetch_pack_diag_url_matches_validated_hosts_ports_and_paths() {
    let root = tempfile::tempdir().unwrap();
    let probe = root.path().join("probe.git");
    init_bare(&probe);
    let env = crate::testing::clean_env(None, &probe, &[]);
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
