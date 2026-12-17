use std::os::unix::fs::symlink;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use beadroll_core::board::DEFAULT_BOARD_REF;
use beadroll_git::{Cancel, Deadline, ObjectFormat};
use beadroll_store::{BoardMeta, BoardStore, ForceMode, ForgetTarget, forget_board, layout};
use beadroll_test_support::{Gate, plumbing_in, raw_tree_entry_literal};

use super::tests_support::{
    TestDir, append_line, default_init_req, detached_settings, init_remote, init_sha1_checkout,
};
use super::*;
use crate::error::Error;

fn make_fifo(path: &Path) {
    let status = Command::new("mkfifo").arg(path).status().unwrap();
    assert!(status.success(), "mkfifo failed for {}", path.display());
}

#[test]
fn oversized_replacement_commit_marks_publication_dirty_and_blocks_safe_forget() {
    let dir = TestDir::new();
    let root = dir.path();
    let checkout = init_sha1_checkout(root);
    let remote = init_remote(root, "origin", ObjectFormat::Sha1);
    let home = root.join("home");
    let settings = detached_settings(&home, &checkout, None);

    let init = init_board(Arc::clone(&settings), default_init_req(&remote, &checkout)).unwrap();
    append_line(&init.store, r#"{"v":2,"id":"before-oversized-rollback"}"#);
    exchange_board(&init.store, &mut NoopBoardValidator, None, Deadline::Never).unwrap();
    assert!(
        !init
            .store
            .dir()
            .join(layout::BOARD_PUBLICATION_DIRTY)
            .exists()
    );

    // Replace remote ref with a valid commit (> 4 MiB) whose tree omits our published segment.
    let init_tree = plumbing_in(
        &remote,
        &["rev-parse", &format!("{}^{{tree}}", init.tip)],
        None,
    );
    let big_msg = "X".repeat(4 * 1024 * 1024 + 4096);
    let big_commit = plumbing_in(
        &remote,
        &["commit-tree", init_tree.trim()],
        Some(big_msg.as_bytes()),
    );
    plumbing_in(
        &remote,
        &["update-ref", DEFAULT_BOARD_REF, big_commit.trim()],
        None,
    );

    for _ in 0..2 {
        let err = pull_board(&init.store, &mut NoopBoardValidator, Deadline::Never).unwrap_err();
        assert!(matches!(err, Error::GitError(_)), "{err}");
        assert!(
            init.store
                .dir()
                .join(layout::BOARD_PUBLICATION_DIRTY)
                .exists(),
            "publication-dirty must persist across failed pulls of oversized replacement commits"
        );
    }
    let forget_err = forget_board(
        &settings,
        ForgetTarget::Alias("company"),
        ForceMode::Safe,
        Deadline::Never,
        None,
    )
    .unwrap_err();
    assert!(
        forget_err.to_string().contains("publication-dirty"),
        "{forget_err}"
    );
}

#[test]
fn cancelled_push_ack_rollback_to_cached_ref_with_ws_lock_timeout_blocks_safe_forget() {
    let dir = TestDir::new();
    let root = dir.path();
    let checkout = init_sha1_checkout(root);
    let remote = init_remote(root, "origin", ObjectFormat::Sha1);
    let home = root.join("home");
    let settings = detached_settings(&home, &checkout, None);

    let init = init_board(Arc::clone(&settings), default_init_req(&remote, &checkout)).unwrap();
    append_line(&init.store, r#"{"v":2,"id":"after-ok-cancel-seg"}"#);

    // Cancel at push.after-ok: meta.json records the accepted segment while refs/beads/remote
    // stays at init.tip.
    let cancel = Arc::new(Cancel::new().unwrap());
    let gate = Gate::from_path(root.join("push-after-ok-dirty"));
    let fp = gate.at("push.after-ok");
    let mut settings_mut = (*detached_settings(&home, &checkout, Some(&fp))).clone();
    settings_mut.git = settings_mut.git.with_deadline(
        Deadline::after(Duration::from_secs(30)),
        Arc::clone(&cancel),
    );
    let cancel_settings = Arc::new(settings_mut);
    let store_push = BoardStore::open_alias(cancel_settings, "company").unwrap();
    let done = Arc::new(AtomicBool::new(false));
    let done_bg = Arc::clone(&done);
    let handle = std::thread::spawn(move || {
        let res = exchange_board(&store_push, &mut NoopBoardValidator, None, Deadline::Never);
        done_bg.store(true, Ordering::SeqCst);
        res
    });
    gate.meet(&|| done.load(Ordering::SeqCst), || {
        cancel.cancel();
    })
    .expect("push thread missed push.after-ok gate");
    let push_err = handle.join().unwrap().unwrap_err();
    assert_eq!(push_err.publication, BoardPublication::Confirmed);
    assert!(push_err.error.interrupted(), "{}", push_err.error);

    // Roll the remote back to init.tip (identical to cached refs/beads/remote) while ws.lock
    // is held past the pull's deadline.
    plumbing_in(
        &remote,
        &["update-ref", DEFAULT_BOARD_REF, init.tip.as_str()],
        None,
    );
    let ws_lock = init.store.lock_ws(Deadline::Never, None).unwrap();
    let store_pull = BoardStore::open_alias(Arc::clone(&settings), "company").unwrap();
    let err = pull_board(
        &store_pull,
        &mut NoopBoardValidator,
        Deadline::after(Duration::from_millis(250)),
    )
    .unwrap_err();
    assert!(err.interrupted(), "{err}");
    drop(ws_lock);
    assert!(
        init.store
            .dir()
            .join(layout::BOARD_PUBLICATION_DIRTY)
            .exists(),
        "fresh fetch must mark publication-dirty even when tip equals cached refs/beads/remote"
    );
    let forget_err = forget_board(
        &settings,
        ForgetTarget::Alias("company"),
        ForceMode::Safe,
        Deadline::Never,
        None,
    )
    .unwrap_err();
    assert!(
        forget_err.to_string().contains("publication-dirty"),
        "{forget_err}"
    );
}

#[test]
fn dirty_marker_eio_falls_back_to_meta_invalidation_and_annotates_double_failure() {
    let dir = TestDir::new();
    let root = dir.path();
    let checkout = init_sha1_checkout(root);
    let remote = init_remote(root, "origin", ObjectFormat::Sha1);
    let home = root.join("home");
    let settings = detached_settings(&home, &checkout, None);

    let init = init_board(Arc::clone(&settings), default_init_req(&remote, &checkout)).unwrap();
    append_line(&init.store, r#"{"v":2,"id":"dirty-eio-fallback"}"#);
    exchange_board(&init.store, &mut NoopBoardValidator, None, Deadline::Never).unwrap();
    plumbing_in(
        &remote,
        &["update-ref", DEFAULT_BOARD_REF, init.tip.as_str()],
        None,
    );

    // 1. publication-dirty write fails with EIO, while meta.json is writable: returns the EIO
    // and invalidates meta.json published_state so safe forget is refused.
    let eio_settings = detached_settings(
        &home,
        &checkout,
        Some("atomic-write:publication-dirty=errno(EIO)"),
    );
    let eio_store = BoardStore::open_alias(Arc::clone(&eio_settings), "company").unwrap();
    let err = pull_board(&eio_store, &mut NoopBoardValidator, Deadline::Never).unwrap_err();
    assert!(
        matches!(err, Error::Store(beadroll_store::Error::Io(_))),
        "{err}"
    );
    let meta = BoardMeta::read(init.store.dir()).unwrap();
    assert!(
        meta.published_state
            .as_ref()
            .is_some_and(|p| p.segments.is_empty()),
        "meta.json published_state must be cleared on publication-dirty EIO fallback"
    );
    let forget_err = forget_board(
        &settings,
        ForgetTarget::Alias("company"),
        ForceMode::Safe,
        Deadline::Never,
        None,
    )
    .unwrap_err();
    assert!(
        forget_err.to_string().contains("unpublished"),
        "{forget_err}"
    );

    // 2. Isolate double EIO on a fresh store whose meta.json still has populated published_state.
    let remote2 = init_remote(root, "origin2", ObjectFormat::Sha1);
    let home2 = root.join("home2");
    let settings2 = detached_settings(&home2, &checkout, None);
    let init2 = init_board(
        Arc::clone(&settings2),
        default_init_req(&remote2, &checkout),
    )
    .unwrap();
    append_line(&init2.store, r#"{"v":2,"id":"double-eio-populated"}"#);
    exchange_board(&init2.store, &mut NoopBoardValidator, None, Deadline::Never).unwrap();
    assert!(
        !BoardMeta::read(init2.store.dir())
            .unwrap()
            .published_state
            .unwrap()
            .segments
            .is_empty()
    );
    plumbing_in(
        &remote2,
        &["update-ref", DEFAULT_BOARD_REF, init2.tip.as_str()],
        None,
    );
    let both_settings = detached_settings(
        &home2,
        &checkout,
        Some("atomic-write:publication-dirty=errno(EIO);atomic-write:meta.json=errno(EIO)"),
    );
    let both_store = BoardStore::open_alias(Arc::clone(&both_settings), "company").unwrap();
    let err2 = pull_board(&both_store, &mut NoopBoardValidator, Deadline::Never).unwrap_err();
    match err2 {
        Error::WithHint { source, hint } => {
            assert!(
                matches!(*source, Error::Store(beadroll_store::Error::Io(_))),
                "{source}"
            );
            assert!(hint.contains("bead board sync"), "{hint}");
            assert!(hint.contains("bead board leave --forget"), "{hint}");
        }
        other => panic!("expected Error::WithHint, got {other}"),
    }
    assert!(
        !BoardMeta::read(init2.store.dir())
            .unwrap()
            .published_state
            .unwrap()
            .segments
            .is_empty()
    );
}

#[test]
fn non_directory_refs_parents_and_object_store_redirects_self_heal_via_rebuild() {
    let dir = TestDir::new();
    let root = dir.path();
    let checkout = init_sha1_checkout(root);
    let remote = init_remote(root, "origin", ObjectFormat::Sha1);
    let sentinel = root.join("sentinel-objects");
    std::fs::create_dir_all(&sentinel).unwrap();
    let sentinel_file = sentinel.join("keep");
    std::fs::write(&sentinel_file, b"untouched").unwrap();
    let home = root.join("home");
    let settings = detached_settings(&home, &checkout, None);

    let init = init_board(Arc::clone(&settings), default_init_req(&remote, &checkout)).unwrap();
    pull_board(&init.store, &mut NoopBoardValidator, Deadline::Never).unwrap();
    let sync_git = init.store.sync_git_dir();

    // 1. Regular file at sync.git/refs must report SyncRepoDamaged and self-heal.
    std::fs::remove_dir_all(sync_git.join("refs")).unwrap();
    std::fs::write(sync_git.join("refs"), b"not-a-dir").unwrap();
    let p_refs = pull_board(&init.store, &mut NoopBoardValidator, Deadline::Never).unwrap();
    assert!(p_refs.rebuilt.is_some());

    // 2. Regular file at sync.git/refs/beads must report SyncRepoDamaged and self-heal.
    std::fs::remove_dir_all(sync_git.join("refs/beads")).unwrap();
    std::fs::write(sync_git.join("refs/beads"), b"not-a-dir").unwrap();
    let p_beads = pull_board(&init.store, &mut NoopBoardValidator, Deadline::Never).unwrap();
    assert!(p_beads.rebuilt.is_some());

    // 3. Symlinked objects/ab fan-out directory must self-heal without touching external files.
    let fanout = sync_git.join("objects/ab");
    let _ = std::fs::remove_dir_all(&fanout);
    symlink(&sentinel, &fanout).unwrap();
    let p_fanout = pull_board(&init.store, &mut NoopBoardValidator, Deadline::Never).unwrap();
    assert!(p_fanout.rebuilt.is_some());
    assert_eq!(std::fs::read(&sentinel_file).unwrap(), b"untouched");

    // 4. FIFOs at objects/info/alternates and shallow must self-heal without blocking.
    std::fs::create_dir_all(sync_git.join("objects/info")).unwrap();
    make_fifo(&sync_git.join("objects/info/alternates"));
    let p_alt = pull_board(&init.store, &mut NoopBoardValidator, Deadline::Never).unwrap();
    assert!(p_alt.rebuilt.is_some());

    make_fifo(&sync_git.join("shallow"));
    let p_shallow = pull_board(&init.store, &mut NoopBoardValidator, Deadline::Never).unwrap();
    assert!(p_shallow.rebuilt.is_some());

    std::fs::create_dir_all(sync_git.join("info")).unwrap();
    std::fs::write(sync_git.join("info/grafts"), b"0000\n").unwrap();
    let p_grafts = pull_board(&init.store, &mut NoopBoardValidator, Deadline::Never).unwrap();
    assert!(p_grafts.rebuilt.is_some());

    // 5. mark_publication_dirty never recreates a retired store directory.
    let tlock = init.store.lock_transport(Deadline::Never, None).unwrap();
    let store_dir = init.store.dir().to_path_buf();
    std::fs::remove_dir_all(&store_dir).unwrap();
    assert!(tlock.mark_publication_dirty().is_err());
    assert!(!store_dir.exists());
}

#[test]
fn type_confused_non_blob_manifest_returns_remote_damaged_and_blocks_safe_forget() {
    let dir = TestDir::new();
    let root = dir.path();
    let checkout = init_sha1_checkout(root);
    let remote = init_remote(root, "origin", ObjectFormat::Sha1);
    let home = root.join("home");
    let settings = detached_settings(&home, &checkout, None);

    let init = init_board(Arc::clone(&settings), default_init_req(&remote, &checkout)).unwrap();
    append_line(&init.store, r#"{"v":2,"id":"before-type-confused"}"#);
    exchange_board(&init.store, &mut NoopBoardValidator, None, Deadline::Never).unwrap();

    // Build a root tree where `100644 manifest.json` points to a valid tree object (non-blob).
    // Seed the exact objects in both remote and sync.git so local Git upload-pack negotiates
    // them as already-present (modeling a non-validating remote server) and check_board_manifest
    // exercises the type-confusion classifier directly.
    let empty_tree = plumbing_in(&remote, &["mktree"], Some(b""));
    let mut bad_root = raw_tree_entry_literal("40000", b"events", empty_tree.trim());
    bad_root.extend_from_slice(&raw_tree_entry_literal(
        "100644",
        b"manifest.json",
        empty_tree.trim(),
    ));
    let sync_git = init.store.sync_git_dir();
    let _ = plumbing_in(&sync_git, &["mktree"], Some(b""));
    let bad_root_oid = plumbing_in(
        &remote,
        &["hash-object", "-w", "-t", "tree", "--literally", "--stdin"],
        Some(&bad_root),
    );
    let _ = plumbing_in(
        &sync_git,
        &["hash-object", "-w", "-t", "tree", "--literally", "--stdin"],
        Some(&bad_root),
    );
    let commit_raw = format!(
        "tree {}\nparent {}\nauthor a <a@a> 0 +0000\ncommitter a <a@a> 0 +0000\n\ntype-confused manifest\n",
        bad_root_oid.trim(),
        init.tip
    );
    let bad_commit = plumbing_in(
        &remote,
        &["hash-object", "-w", "-t", "commit", "--stdin"],
        Some(commit_raw.as_bytes()),
    );
    let sync_commit = plumbing_in(
        &sync_git,
        &["hash-object", "-w", "-t", "commit", "--stdin"],
        Some(commit_raw.as_bytes()),
    );
    assert_eq!(sync_commit.trim(), bad_commit.trim());
    plumbing_in(
        &remote,
        &["update-ref", DEFAULT_BOARD_REF, bad_commit.trim()],
        None,
    );
    plumbing_in(
        &sync_git,
        &["update-ref", "refs/beads/have-seed", bad_commit.trim()],
        None,
    );

    let err = pull_board(&init.store, &mut NoopBoardValidator, Deadline::Never).unwrap_err();
    assert!(matches!(err, Error::RemoteDamaged(_)), "{err}");
    let forget_err = forget_board(
        &settings,
        ForgetTarget::Alias("company"),
        ForceMode::Safe,
        Deadline::Never,
        None,
    )
    .unwrap_err();
    assert!(
        forget_err.to_string().contains("unpublished"),
        "{forget_err}"
    );
}

#[test]
fn exchange_cancel_after_fetch_marks_dirty_before_cancel_and_unreachable_clears_fresh_marker() {
    let dir = TestDir::new();
    let root = dir.path();
    let checkout = init_sha1_checkout(root);
    let remote = init_remote(root, "origin", ObjectFormat::Sha1);
    let home = root.join("home");
    let settings = detached_settings(&home, &checkout, None);

    let init = init_board(Arc::clone(&settings), default_init_req(&remote, &checkout)).unwrap();
    append_line(&init.store, r#"{"v":2,"id":"before-after-fetch-cancel"}"#);
    exchange_board(&init.store, &mut NoopBoardValidator, None, Deadline::Never).unwrap();

    // 1. Clean offline pull (RemoteUnreachable inside fetch_into) clears its fresh pre-fetch
    // marker so safe forget still succeeds when everything local is already published.
    let remote_packed = remote.join("packed-refs");
    let saved_packed = std::fs::read(&remote_packed).ok();
    std::fs::write(&remote_packed, b"not-a-valid-remote-packed-refs-line\n").unwrap();
    let offline_err =
        pull_board(&init.store, &mut NoopBoardValidator, Deadline::Never).unwrap_err();
    assert!(
        matches!(offline_err, Error::RemoteUnreachable(_)),
        "{offline_err}"
    );
    assert!(
        !init
            .store
            .dir()
            .join(layout::BOARD_PUBLICATION_DIRTY)
            .exists()
    );
    match saved_packed {
        Some(bytes) => std::fs::write(&remote_packed, bytes).unwrap(),
        None => std::fs::remove_file(&remote_packed).unwrap(),
    }

    // 2. Roll back remote, then cancel Exchange at fetch.fetched: assert publication-dirty is
    // ALREADY on disk inside the gate BEFORE cancellation runs.
    plumbing_in(
        &remote,
        &["update-ref", DEFAULT_BOARD_REF, init.tip.as_str()],
        None,
    );
    let cancel = Arc::new(Cancel::new().unwrap());
    let gate = Gate::from_path(root.join("fetch-fetched-cancel"));
    let fp = gate.at("fetch.fetched");
    let mut settings_mut = (*detached_settings(&home, &checkout, Some(&fp))).clone();
    settings_mut.git = settings_mut.git.with_deadline(
        Deadline::after(Duration::from_secs(30)),
        Arc::clone(&cancel),
    );
    let cancel_store = BoardStore::open_alias(Arc::new(settings_mut), "company").unwrap();
    let done = Arc::new(AtomicBool::new(false));
    let done_bg = Arc::clone(&done);
    let handle = std::thread::spawn(move || {
        let res = exchange_board(
            &cancel_store,
            &mut NoopBoardValidator,
            None,
            Deadline::Never,
        );
        done_bg.store(true, Ordering::SeqCst);
        res
    });
    let dirty_path = init.store.dir().join(layout::BOARD_PUBLICATION_DIRTY);
    gate.meet(&|| done.load(Ordering::SeqCst), || {
        assert!(
            dirty_path.exists(),
            "publication-dirty must exist BEFORE fetch.fetched and cancellation"
        );
        cancel.cancel();
    })
    .expect("exchange missed fetch.fetched gate");
    let fail = handle.join().unwrap().unwrap_err();
    assert!(fail.error.interrupted(), "{}", fail.error);
    assert!(dirty_path.exists());
    let forget_err = forget_board(
        &settings,
        ForgetTarget::Alias("company"),
        ForceMode::Safe,
        Deadline::Never,
        None,
    )
    .unwrap_err();
    assert!(
        forget_err.to_string().contains("publication-dirty"),
        "{forget_err}"
    );
}
