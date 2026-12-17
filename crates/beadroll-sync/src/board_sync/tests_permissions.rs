use std::ffi::OsString;
use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::sync::Arc;

use beadroll_git::{Deadline, ObjectFormat};
use beadroll_store::{BoardStore, layout};
use beadroll_test_support::{git_on_path, shell_quoted, skipped_as_root};

use super::merge::{path_absent, read_if_present, regular_file_present};
use super::tests_support::{
    TestDir, append_line, default_init_req, detached_settings, init_remote, init_sha1_checkout,
};
use super::*;
use crate::error::Error;

#[test]
fn segment_metadata_error_never_overwrites_and_unwritable_fetch_ref_preserves_dirty() {
    if skipped_as_root("chmod 000/500 permission checks") {
        return;
    }
    let dir = TestDir::new();
    let root = dir.path();
    let checkout = init_sha1_checkout(root);
    let remote = init_remote(root, "origin", ObjectFormat::Sha1);
    let home = root.join("home");
    let settings = detached_settings(&home, &checkout, None);

    // 1. Directly verify merge metadata helpers distinguish NotFound, non-regular entries, and
    // non-NotFound OS errors (EACCES) without swallowing errors as missing files.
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

    let init = init_board(Arc::clone(&settings), default_init_req(&remote, &checkout)).unwrap();
    append_line(&init.store, r#"{"v":2,"id":"base-a"}"#);
    exchange_board(&init.store, &mut NoopBoardValidator, None, Deadline::Never).unwrap();
    append_line(&init.store, r#"{"v":2,"id":"local-x"}"#);

    // 2. Make sync.git/refs/beads/fetch unwritable: fetch must fail with GitError (not
    // RemoteUnreachable) and preserve publication-dirty on disk.
    let fetch_dir = init.store.sync_git_dir().join("refs/beads/fetch");
    std::fs::create_dir_all(&fetch_dir).unwrap();
    let dirty_path = init.store.dir().join(layout::BOARD_PUBLICATION_DIRTY);
    let _ = std::fs::remove_file(&dirty_path);
    std::fs::set_permissions(&fetch_dir, std::fs::Permissions::from_mode(0o500)).unwrap();
    let fetch_res = pull_board(&init.store, &mut NoopBoardValidator, Deadline::Never);
    std::fs::set_permissions(&fetch_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    let fetch_err = fetch_res.unwrap_err();
    assert!(matches!(fetch_err, Error::GitError(_)), "{fetch_err}");
    assert!(dirty_path.exists());

    // 3. Local Permission denied on attempt 1 must NOT retry into attempt 2 connection refused.
    let _ = std::fs::remove_file(&dirty_path);
    let bin = root.join("perm-bin");
    std::fs::create_dir_all(&bin).unwrap();
    let seen = root.join("perm-seen");
    let retried = root.join("perm-retried");
    let shim = bin.join("git");
    std::fs::write(
        &shim,
        format!(
            "#!/bin/sh\nfor a in \"$@\"; do\n  if [ \"$a\" = fetch ]; then\n    \
             if [ -f {} ]; then : > {}; echo 'connection refused' >&2; exit 1; fi\n    \
             : > {}\n    echo \"error: cannot lock ref 'refs/beads/fetch/race': Permission denied\" >&2\n    \
             exit 1\n  fi\ndone\nexec {} \"$@\"\n",
            shell_quoted(&seen),
            shell_quoted(&retried),
            shell_quoted(&seen),
            shell_quoted(git_on_path()),
        ),
    )
    .unwrap();
    std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut perm_settings = (*detached_settings(&home, &checkout, None)).clone();
    let mut vars = perm_settings.git.vars().clone();
    let mut pv = OsString::from(bin.as_os_str());
    pv.push(":");
    if let Some(cur) = vars.get(std::ffi::OsStr::new("PATH")) {
        pv.push(cur);
    }
    vars.insert(OsString::from("PATH"), pv);
    perm_settings.git = perm_settings.git.with_vars(vars).unwrap();
    let perm_store = BoardStore::open_alias(Arc::new(perm_settings), "company").unwrap();
    let perm_err = pull_board(&perm_store, &mut NoopBoardValidator, Deadline::Never).unwrap_err();
    assert!(matches!(perm_err, Error::GitError(_)), "{perm_err}");
    assert!(!retried.exists(), "local permission error must not retry");
    assert!(
        dirty_path.exists(),
        "local permission error must preserve publication-dirty"
    );
}
