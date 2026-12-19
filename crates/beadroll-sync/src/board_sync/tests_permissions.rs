use std::ffi::OsString;
use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::path::Path;
use std::sync::Arc;

use beadroll_git::{Deadline, ObjectFormat};
use beadroll_store::{BoardStore, Settings, layout};
use beadroll_test_support::{git_on_path, shell_quoted, skipped_as_root};

use super::merge::{path_absent, read_if_present, regular_file_present};
use super::tests_support::{
    TestDir, append_line, default_init_req, detached_settings, init_remote, init_sha1_checkout,
};
use super::*;
use crate::error::Error;

fn settings_with_git_shim(
    home: &Path,
    checkout: &Path,
    bin_dir: &Path,
    fetch_body: &str,
) -> Arc<Settings> {
    std::fs::create_dir_all(bin_dir).unwrap();
    let shim = bin_dir.join("git");
    std::fs::write(
        &shim,
        format!(
            "#!/bin/sh\nfor a in \"$@\"; do\n  if [ \"$a\" = fetch ]; then\n{fetch_body}\n  fi\n\
             done\nexec {} \"$@\"\n",
            shell_quoted(git_on_path()),
        ),
    )
    .unwrap();
    std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut settings = (*detached_settings(home, checkout, None)).clone();
    let mut vars = settings.git.vars().clone();
    let mut pv = OsString::from(bin_dir.as_os_str());
    pv.push(":");
    if let Some(cur) = vars.get(std::ffi::OsStr::new("PATH")) {
        pv.push(cur);
    }
    vars.insert(OsString::from("PATH"), pv);
    settings.git = settings.git.with_vars(vars).unwrap();
    Arc::new(settings)
}

#[test]
fn pull_checks_every_board_segment_before_repairing_any_tail() {
    let dir = TestDir::new();
    let root = dir.path();
    let checkout = init_sha1_checkout(root);
    let remote = init_remote(root, "origin", ObjectFormat::Sha1);
    let init = init_board(
        detached_settings(&root.join("home"), &checkout, None),
        default_init_req(&remote, &checkout),
    )
    .unwrap();
    let replica = init
        .store
        .workspace()
        .events_dir
        .join(init.binding.replica.as_str());
    std::fs::create_dir_all(&replica).unwrap();
    let first = replica.join("000001.jsonl");
    std::fs::write(&first, b"{}").unwrap();
    let invalid = replica.join("000002.jsonl");
    std::fs::create_dir(&invalid).unwrap();

    let err = pull_board(&init.store, &mut NoopBoardValidator, Deadline::Never).unwrap_err();
    assert_eq!(std::fs::read(&first).unwrap(), b"{}");
    assert!(err.to_string().contains("000002.jsonl"), "{err}");
    assert!(err.to_string().contains("regular file"), "{err}");
}

#[test]
fn segment_metadata_helpers_propagate_errors_without_treating_as_missing() {
    if skipped_as_root("chmod 000 permission checks") {
        return;
    }
    let dir = TestDir::new();
    let root = dir.path();

    let probe_dir = root.join("meta-probe");
    std::fs::create_dir_all(&probe_dir).unwrap();
    let missing = probe_dir.join("000001.jsonl");
    assert!(path_absent(&missing).unwrap());
    assert!(!regular_file_present(&missing).unwrap());
    assert!(read_if_present(&missing).unwrap().is_none());

    let dangling = probe_dir.join("000002.jsonl");
    symlink(root.join("no-such-target"), &dangling).unwrap();
    assert!(!path_absent(&dangling).unwrap());
    assert!(matches!(
        regular_file_present(&dangling),
        Err(Error::Store(beadroll_store::Error::Io(_)))
    ));

    let locked_dir = root.join("meta-locked");
    std::fs::create_dir_all(&locked_dir).unwrap();
    let locked_seg = locked_dir.join("000001.jsonl");
    std::fs::write(&locked_seg, b"keep\n").unwrap();
    std::fs::set_permissions(&locked_dir, std::fs::Permissions::from_mode(0o000)).unwrap();
    let abs_res = path_absent(&locked_seg);
    let read_res = read_if_present(&locked_seg);
    std::fs::set_permissions(&locked_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert!(matches!(
        abs_res,
        Err(Error::Store(beadroll_store::Error::Io(_)))
    ));
    assert!(matches!(
        read_res,
        Err(Error::Store(beadroll_store::Error::Io(_)))
    ));
}

#[test]
fn local_fs_fetch_errors_skip_retry_and_rebuild_while_ssh_auth_stays_unreachable() {
    if skipped_as_root("chmod 500 permission checks") {
        return;
    }
    let dir = TestDir::new();
    let root = dir.path();
    let checkout = init_sha1_checkout(root);
    let remote = init_remote(root, "origin", ObjectFormat::Sha1);
    let home = root.join("home");
    let settings = detached_settings(&home, &checkout, None);

    let init = init_board(Arc::clone(&settings), default_init_req(&remote, &checkout)).unwrap();
    append_line(&init.store, r#"{"v":2,"id":"base-a"}"#);
    exchange_board(&init.store, &mut NoopBoardValidator, None, Deadline::Never).unwrap();

    // 1. Unwritable sync.git/refs/beads/fetch fails with GitError and preserves publication-dirty.
    let fetch_dir = init.store.sync_git_dir().join("refs/beads/fetch");
    std::fs::create_dir_all(&fetch_dir).unwrap();
    let dirty_path = init.store.dir().join(layout::BOARD_PUBLICATION_DIRTY);
    let _ = std::fs::remove_file(&dirty_path);
    std::fs::set_permissions(&fetch_dir, std::fs::Permissions::from_mode(0o500)).unwrap();
    let fetch_res = pull_board(&init.store, &mut NoopBoardValidator, Deadline::Never);
    std::fs::set_permissions(&fetch_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert!(matches!(fetch_res.unwrap_err(), Error::GitError(_)));
    assert!(dirty_path.exists());

    // 2. Local Permission denied on attempt 1 does not retry into attempt 2 connection refused.
    let _ = std::fs::remove_file(&dirty_path);
    let seen = root.join("perm-seen");
    let retried = root.join("perm-retried");
    let perm_settings = settings_with_git_shim(
        &home,
        &checkout,
        &root.join("perm-bin"),
        &format!(
            "    if [ -f {} ]; then : > {}; echo 'connection refused' >&2; exit 1; fi\n    \
             : > {}\n    echo \"error: cannot lock ref 'refs/beads/fetch/race': Permission denied\" >&2\n    \
             exit 1",
            shell_quoted(&seen),
            shell_quoted(&retried),
            shell_quoted(&seen),
        ),
    );
    let perm_store = BoardStore::open_alias(perm_settings, "company").unwrap();
    let perm_err = pull_board(&perm_store, &mut NoopBoardValidator, Deadline::Never).unwrap_err();
    assert!(matches!(perm_err, Error::GitError(_)), "{perm_err}");
    assert!(!retried.exists(), "local permission error must not retry");
    assert!(dirty_path.exists());

    // 3. Local ENOSPC during pack ingestion returns GitError WITHOUT rebuilding sync.git.
    let enospc_settings = settings_with_git_shim(
        &home,
        &checkout,
        &root.join("enospc-bin"),
        "    echo 'fatal: write error: No space left on device' >&2\n    \
         echo 'fatal: fetch-pack: invalid index-pack output' >&2\n    exit 128",
    );
    let enospc_store = BoardStore::open_alias(enospc_settings, "company").unwrap();
    let enospc_err =
        pull_board(&enospc_store, &mut NoopBoardValidator, Deadline::Never).unwrap_err();
    assert!(matches!(enospc_err, Error::GitError(_)), "{enospc_err}");
    let damaged_count = std::fs::read_dir(init.store.dir())
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with("sync.git.damaged-")
        })
        .count();
    assert_eq!(
        damaged_count, 0,
        "ENOSPC must not quarantine/rebuild sync.git"
    );

    // 4. SSH Permission denied (publickey) remains RemoteUnreachable.
    let ssh_settings = settings_with_git_shim(
        &home,
        &checkout,
        &root.join("ssh-bin"),
        "    echo 'git@github.com: Permission denied (publickey).' >&2\n    exit 128",
    );
    let ssh_store = BoardStore::open_alias(ssh_settings, "company").unwrap();
    let ssh_err = pull_board(&ssh_store, &mut NoopBoardValidator, Deadline::Never).unwrap_err();
    assert!(matches!(ssh_err, Error::RemoteUnreachable(_)), "{ssh_err}");
}

#[test]
fn ssh_client_warnings_stay_transport_errors_and_readonly_sync_git_skips_rebuild() {
    if skipped_as_root("chmod 500 permission checks") {
        return;
    }
    let dir = TestDir::new();
    let root = dir.path();
    let checkout = init_sha1_checkout(root);
    let remote = init_remote(root, "origin", ObjectFormat::Sha1);
    let home = root.join("home");
    let settings = detached_settings(&home, &checkout, None);

    let init = init_board(Arc::clone(&settings), default_init_req(&remote, &checkout)).unwrap();
    pull_board(&init.store, &mut NoopBoardValidator, Deadline::Never).unwrap();

    // 1. Read-only sync.git (git config --local Permission denied on sync.git/config) must return
    // GitError without quarantining or rebuilding sync.git.
    let sync_git = init.store.sync_git_dir();
    std::fs::set_permissions(&sync_git, std::fs::Permissions::from_mode(0o500)).unwrap();
    let ro_res = pull_board(&init.store, &mut NoopBoardValidator, Deadline::Never);
    std::fs::set_permissions(&sync_git, std::fs::Permissions::from_mode(0o700)).unwrap();
    let ro_err = ro_res.unwrap_err();
    assert_eq!(
        ro_err.code(),
        beadroll_core::code::Code::GitError,
        "{ro_err}"
    );
    assert!(!matches!(ro_err, Error::SyncRepoDamaged(_)), "{ro_err}");
    let damaged_count = std::fs::read_dir(init.store.dir())
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with("sync.git.damaged-")
        })
        .count();
    assert_eq!(damaged_count, 0, "read-only sync.git must not rebuild");

    // 2. SSH client lines (`ssh: connect ...: Permission denied` and `update_known_hosts: ...:
    // Read-only file system`) stay RemoteUnreachable and never masquerade as local disk errors.
    for body in [
        "    echo 'ssh: connect to host git.example.com port 22: Permission denied' >&2\n    exit 128",
        "    echo 'update_known_hosts: hostfile_replace_entries failed for /etc/ssh/known_hosts: Read-only file system' >&2\n    \
         echo 'fatal: the remote end hung up unexpectedly' >&2\n    exit 128",
    ] {
        let ssh_settings =
            settings_with_git_shim(&home, &checkout, &root.join("ssh-lines-bin"), body);
        let ssh_store = BoardStore::open_alias(ssh_settings, "company").unwrap();
        let err = pull_board(&ssh_store, &mut NoopBoardValidator, Deadline::Never).unwrap_err();
        assert!(matches!(err, Error::RemoteUnreachable(_)), "{err}");
    }

    // 3. An SSH known_hosts Read-only warning on stderr must NOT suppress real sync.git damage.
    let seen = root.join("kh-damage-seen");
    let kh_settings = settings_with_git_shim(
        &home,
        &checkout,
        &root.join("kh-damage-bin"),
        &format!(
            "    if [ ! -f {} ]; then\n      : > {}\n      \
             echo 'update_known_hosts: hostfile_replace_entries failed for /etc/ssh/known_hosts: Read-only file system' >&2\n      \
             echo 'fatal: fetch-pack: invalid index-pack output' >&2\n      exit 128\n    fi",
            shell_quoted(&seen),
            shell_quoted(&seen),
        ),
    );
    let kh_store = BoardStore::open_alias(kh_settings, "company").unwrap();
    let healed = pull_board(&kh_store, &mut NoopBoardValidator, Deadline::Never).unwrap();
    assert!(healed.rebuilt.is_some());
}
