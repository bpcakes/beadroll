use std::path::Path;
use std::process::Command;
use std::sync::{Arc, mpsc};
use std::time::Duration;

use beadroll_core::board::DEFAULT_BOARD_REF;
use beadroll_core::code::Code;
use beadroll_core::id::ReplicaId;
use beadroll_git::{Cancel, Deadline, IoError, ObjectFormat};
use beadroll_store::{
    BoardStore, BoardWsLock, ForceMode, ForgetTarget, forget_board, layout, leave_alias,
};
use beadroll_test_support::{
    plumbing_in, raw_tree_entry_literal, replace_loose_object, unpack_objects,
};

use super::init::attach_created_board_hint;
use super::tests_support::{
    TestDir, append_line, default_init_req, default_join_req, detached_settings, init_remote,
    init_sha1_checkout,
};
use super::*;
use crate::error::Error;
use crate::link::{MergeProgress, SyncDirection};

fn make_fifo(path: &Path) {
    let status = Command::new("mkfifo").arg(path).status().unwrap();
    assert!(status.success(), "mkfifo failed for {}", path.display());
}

#[test]
fn sha256_remote_replacement_and_ws_lock_contention_during_invalidation_block_safe_forget() {
    let dir = TestDir::new();
    let root = dir.path();
    let checkout = init_sha1_checkout(root);
    let remote = init_remote(root, "origin", ObjectFormat::Sha1);
    let home = root.join("home");
    let settings = detached_settings(&home, &checkout, None);

    let init = init_board(Arc::clone(&settings), default_init_req(&remote, &checkout)).unwrap();
    append_line(&init.store, r#"{"v":2,"id":"sha1-only"}"#);
    exchange_board(&init.store, &mut NoopBoardValidator, None, Deadline::Never).unwrap();

    // 1. Replace the SHA-1 remote with a SHA-256 repository at the same path: pull returns
    // Config AND clears published_state so safe forget is refused.
    std::fs::remove_dir_all(&remote).unwrap();
    let replacement = init_remote(root, "replacement", ObjectFormat::Sha256);
    std::fs::rename(&replacement, &remote).unwrap();
    let empty_tree = plumbing_in(&remote, &["mktree"], Some(b""));
    let seed_commit = plumbing_in(
        &remote,
        &["commit-tree", empty_tree.trim(), "-m", "sha256 seed"],
        None,
    );
    plumbing_in(
        &remote,
        &["update-ref", DEFAULT_BOARD_REF, seed_commit.trim()],
        None,
    );
    let fmt_err = pull_board(&init.store, &mut NoopBoardValidator, Deadline::Never).unwrap_err();
    assert!(
        matches!(fmt_err, Error::Store(beadroll_store::Error::Config(_))),
        "{fmt_err}"
    );
    assert!(
        forget_board(
            &settings,
            ForgetTarget::Alias("company"),
            ForceMode::Safe,
            Deadline::Never,
            None,
        )
        .is_err()
    );

    // 2. If ws.lock is held across invalidation when the remote ref disappears, transport.lock
    // persists publication-dirty so safe forget still refuses after ws.lock is released.
    let remote2 = init_remote(root, "origin2", ObjectFormat::Sha1);
    let home2 = root.join("home2");
    let settings2 = detached_settings(&home2, &checkout, None);
    let init2 = init_board(
        Arc::clone(&settings2),
        default_init_req(&remote2, &checkout),
    )
    .unwrap();
    append_line(&init2.store, r#"{"v":2,"id":"ws-lock-contested"}"#);
    exchange_board(&init2.store, &mut NoopBoardValidator, None, Deadline::Never).unwrap();
    plumbing_in(&remote2, &["update-ref", "-d", DEFAULT_BOARD_REF], None);

    let ws_lock = init2.store.lock_ws(Deadline::Never, None).unwrap();
    let store_bg = BoardStore::open_alias(Arc::clone(&settings2), "company").unwrap();
    let (tx, rx) = mpsc::channel();
    let handle = std::thread::spawn(move || {
        let res = pull_board(&store_bg, &mut NoopBoardValidator, Deadline::Never);
        let _ = tx.send(());
        res
    });
    rx.recv().unwrap();
    drop(ws_lock);
    let del_err = handle.join().unwrap().unwrap_err();
    assert!(matches!(del_err, Error::ManifestMissing(_)), "{del_err}");
    assert!(
        init2
            .store
            .dir()
            .join(layout::BOARD_PUBLICATION_DIRTY)
            .exists()
    );
    assert!(
        forget_board(
            &settings2,
            ForgetTarget::Alias("company"),
            ForceMode::Safe,
            Deadline::Never,
            None,
        )
        .is_err()
    );
}

#[test]
fn commondir_fifo_incomplete_cache_self_heal_and_packed_refs_url_stays_unreachable() {
    let dir = TestDir::new();
    let root = dir.path();
    let checkout = init_sha1_checkout(root);
    let remote = init_remote(root, "origin", ObjectFormat::Sha1);
    let sentinel = init_remote(root, "sentinel", ObjectFormat::Sha1);
    let home = root.join("home");
    let settings = detached_settings(&home, &checkout, None);

    let init = init_board(Arc::clone(&settings), default_init_req(&remote, &checkout)).unwrap();
    pull_board(&init.store, &mut NoopBoardValidator, Deadline::Never).unwrap();
    let sync_git = init.store.sync_git_dir();

    // 1. commondir pointing at another repo must quarantine sync.git without mutating sentinel.
    let sentinel_cfg = std::fs::read(sentinel.join("config")).unwrap();
    std::fs::write(
        sync_git.join("commondir"),
        format!("{}\n", sentinel.display()),
    )
    .unwrap();
    let p_cd = pull_board(&init.store, &mut NoopBoardValidator, Deadline::Never).unwrap();
    assert!(p_cd.rebuilt.is_some());
    assert_eq!(
        std::fs::read(sentinel.join("config")).unwrap(),
        sentinel_cfg
    );
    assert!(!sentinel.join("refs/beads/remote").exists());

    // 2. FIFO at sync.git/config and sync.git/journal-memo must rebuild without blocking.
    std::fs::remove_file(sync_git.join("config")).unwrap();
    make_fifo(&sync_git.join("config"));
    let p_fifo_cfg = pull_board(&init.store, &mut NoopBoardValidator, Deadline::Never).unwrap();
    assert!(p_fifo_cfg.rebuilt.is_some());

    let memo_file = sync_git.join("journal-memo");
    let _ = std::fs::remove_file(&memo_file);
    make_fifo(&memo_file);
    let p_fifo_memo = pull_board(&init.store, &mut NoopBoardValidator, Deadline::Never).unwrap();
    assert!(p_fifo_memo.rebuilt.is_some());

    // 3. Incomplete existing sync.git (missing HEAD) must self-heal via rebuild.
    std::fs::remove_file(sync_git.join("HEAD")).unwrap();
    let p_inc = pull_board(&init.store, &mut NoopBoardValidator, Deadline::Never).unwrap();
    assert!(p_inc.rebuilt.is_some());

    // 4. Remote whose path contains "packed-refs" (or whose own remote packed-refs is corrupt)
    // must report RemoteUnreachable WITHOUT rebuilding healthy local sync.git.
    let packed_remote = root.join("packed-refs.git");
    std::fs::rename(&remote, &packed_remote).unwrap();
    let home_pr = root.join("home-pr");
    let settings_pr = detached_settings(&home_pr, &checkout, None);
    let joined_pr = join_board(
        Arc::clone(&settings_pr),
        default_join_req(&packed_remote, &checkout),
    )
    .unwrap();
    std::fs::write(
        packed_remote.join("packed-refs"),
        b"not-a-valid-remote-packed-refs-line\n",
    )
    .unwrap();
    let err = pull_board(&joined_pr.store, &mut NoopBoardValidator, Deadline::Never).unwrap_err();
    assert!(matches!(err, Error::RemoteUnreachable(_)), "{err}");
    std::fs::remove_file(packed_remote.join("HEAD")).unwrap();
    let err2 = pull_board(&joined_pr.store, &mut NoopBoardValidator, Deadline::Never).unwrap_err();
    assert!(
        matches!(err2, Error::Store(beadroll_store::Error::Config(_))),
        "{err2}"
    );
    let damaged_entries = std::fs::read_dir(joined_pr.store.dir())
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with("sync.git.damaged-")
        })
        .count();
    assert_eq!(damaged_entries, 0, "healthy sync.git must not be rebuilt");
}

#[test]
fn rebind_reattach_config_lock_and_nested_oversized_tag_self_heal() {
    let dir = TestDir::new();
    let root = dir.path();
    let checkout = init_sha1_checkout(root);
    let remote = init_remote(root, "origin", ObjectFormat::Sha1);
    let home = root.join("home");
    let settings = detached_settings(&home, &checkout, None);

    let init = init_board(Arc::clone(&settings), default_init_req(&remote, &checkout)).unwrap();
    pull_board(&init.store, &mut NoopBoardValidator, Deadline::Never).unwrap();
    let sync_git = init.store.sync_git_dir();

    // 1. Stranded sync.git/config.lock self-heals during rebind_board and retained join_board.
    std::fs::write(sync_git.join("config.lock"), b"stale").unwrap();
    rebind_board(
        Arc::clone(&settings),
        BoardRebindRequest {
            alias: "company".to_owned(),
            new_remote: remote.to_str().unwrap().to_owned(),
            caller_cwd: checkout.clone(),
            ssh_command: SshCommandUpdate::Keep,
            force: ForceMode::Safe,
            lock_deadline: Deadline::Never,
        },
    )
    .unwrap();
    leave_alias(&settings, "company", Deadline::Never, None).unwrap();
    std::fs::write(sync_git.join("config.lock"), b"stale").unwrap();
    let reattached =
        join_board(Arc::clone(&settings), default_join_req(&remote, &checkout)).unwrap();
    assert!(reattached.reattached);

    // 2. Oversized corrupt inner tag in outer_tag -> inner_tag -> commit rebuilds sync.git.
    let inner_tag = plumbing_in(
        &remote,
        &["mktag"],
        Some(
            format!(
                "object {}\ntype commit\ntag inner\ntagger a <a@a> 0 +0000\n\ninner\n",
                init.tip
            )
            .as_bytes(),
        ),
    );
    let outer_tag = plumbing_in(
        &remote,
        &["mktag"],
        Some(
            format!(
                "object {}\ntype tag\ntag outer\ntagger a <a@a> 0 +0000\n\nouter\n",
                inner_tag.trim()
            )
            .as_bytes(),
        ),
    );
    plumbing_in(
        &remote,
        &["update-ref", DEFAULT_BOARD_REF, outer_tag.trim()],
        None,
    );
    pull_board(&reattached.store, &mut NoopBoardValidator, Deadline::Never).unwrap();
    unpack_objects(&sync_git);
    let big_body = "Y".repeat(4 * 1024 * 1024 + 4096);
    let big_tag = format!(
        "object {}\ntype commit\ntag inner\ntagger a <a@a> 0 +0000\n\n{big_body}\n",
        init.tip
    );
    let big_tag_oid = plumbing_in(
        &sync_git,
        &["hash-object", "-w", "-t", "tag", "--stdin"],
        Some(big_tag.as_bytes()),
    );
    replace_loose_object(&sync_git, inner_tag.trim(), big_tag_oid.trim());
    let p_tag = pull_board(&reattached.store, &mut NoopBoardValidator, Deadline::Never).unwrap();
    assert!(p_tag.rebuilt.is_some());
}

fn commit_board_root(remote: &Path, root_oid: &str, parent: &str, msg: &str) -> String {
    let commit = plumbing_in(
        remote,
        &["commit-tree", root_oid, "-p", parent, "-m", msg],
        None,
    );
    plumbing_in(
        remote,
        &["update-ref", DEFAULT_BOARD_REF, commit.trim()],
        None,
    );
    commit.trim().to_owned()
}

#[test]
fn mixed_gap_before_shared_and_zero_padded_events_root_return_remote_damaged() {
    let dir = TestDir::new();
    let root = dir.path();
    let checkout = init_sha1_checkout(root);
    let remote = init_remote(root, "origin", ObjectFormat::Sha1);
    let settings = detached_settings(&root.join("home"), &checkout, None);
    let init = init_board(Arc::clone(&settings), default_init_req(&remote, &checkout)).unwrap();

    // 1. Mixed gap before shared segment (local [1,2,4,5] vs remote [1,3,4]) -> RemoteDamaged.
    let manifest_oid = plumbing_in(
        &remote,
        &["rev-parse", &format!("{}:manifest.json", init.tip)],
        None,
    );
    let blob = plumbing_in(
        &remote,
        &["hash-object", "-w", "--stdin"],
        Some(b"{\"v\":2,\"id\":\"m\"}\n"),
    );
    let foreign = ReplicaId::parse("beefcafe").unwrap();
    let fdir = init.store.dir().join("events").join(foreign.as_str());
    std::fs::create_dir_all(&fdir).unwrap();
    for seg in [
        "000001.jsonl",
        "000002.jsonl",
        "000004.jsonl",
        "000005.jsonl",
    ] {
        std::fs::write(fdir.join(seg), "{\"v\":2,\"id\":\"m\"}\n").unwrap();
    }
    let b = blob.trim();
    let rep_entries = format!(
        "100644 blob {b}\t000001.jsonl\n100644 blob {b}\t000003.jsonl\n100644 blob {b}\t000004.jsonl\n"
    );
    let rep_tree = plumbing_in(&remote, &["mktree"], Some(rep_entries.as_bytes()));
    let ev_tree = plumbing_in(
        &remote,
        &["mktree"],
        Some(format!("040000 tree {}\t{foreign}\n", rep_tree.trim()).as_bytes()),
    );
    let root_entries = format!(
        "040000 tree {}\tevents\n100644 blob {}\tmanifest.json\n",
        ev_tree.trim(),
        manifest_oid.trim()
    );
    let rt = plumbing_in(&remote, &["mktree"], Some(root_entries.as_bytes()));
    let c_gap = commit_board_root(&remote, rt.trim(), init.tip.as_str(), "mixed gap");
    let gap_err = pull_board(&init.store, &mut NoopBoardValidator, Deadline::Never).unwrap_err();
    assert!(matches!(gap_err, Error::RemoteDamaged(_)), "{gap_err}");
    assert!(fdir.join("000002.jsonl").exists());
    assert!(fdir.join("000005.jsonl").exists());

    // 2. Zero-padded root events mode bytes "040000" must be rejected as RemoteDamaged.
    let empty_ev = plumbing_in(&remote, &["mktree"], Some(b""));
    let mut padded_root = raw_tree_entry_literal("040000", b"events", empty_ev.trim());
    padded_root.extend_from_slice(&raw_tree_entry_literal(
        "100644",
        b"manifest.json",
        manifest_oid.trim(),
    ));
    let padded_root_oid = plumbing_in(
        &remote,
        &["hash-object", "-w", "-t", "tree", "--literally", "--stdin"],
        Some(&padded_root),
    );
    commit_board_root(
        &remote,
        padded_root_oid.trim(),
        &c_gap,
        "zero-padded events",
    );
    let pad_err = pull_board(&init.store, &mut NoopBoardValidator, Deadline::Never).unwrap_err();
    assert!(matches!(pad_err, Error::RemoteDamaged(_)), "{pad_err}");
}

struct CancellingValidator(Arc<Cancel>);

impl BoardValidator for CancellingValidator {
    type State = ();

    fn validate_after_merge(
        &mut self,
        _ws_lock: &BoardWsLock<'_>,
        _direction: SyncDirection,
        _progress: MergeProgress,
    ) -> Result<(), Error> {
        self.0.cancel();
        Ok(())
    }
}

struct CancellingErrValidator(Arc<Cancel>);

impl BoardValidator for CancellingErrValidator {
    type State = ();

    fn validate_after_merge(
        &mut self,
        _ws_lock: &BoardWsLock<'_>,
        _direction: SyncDirection,
        _progress: MergeProgress,
    ) -> Result<(), Error> {
        self.0.cancel();
        Err(beadroll_store::Error::Cancelled.into())
    }
}

#[test]
fn unchanged_exchange_cancelled_during_validation_reports_confirmed_and_io_hint_keeps_strerror() {
    let dir = TestDir::new();
    let root = dir.path();
    let checkout = init_sha1_checkout(root);
    let remote = init_remote(root, "origin", ObjectFormat::Sha1);
    let home = root.join("home");
    let settings = detached_settings(&home, &checkout, None);

    init_board(Arc::clone(&settings), default_init_req(&remote, &checkout)).unwrap();
    let cancel = Arc::new(Cancel::new().unwrap());
    let mut c_settings = (*settings).clone();
    c_settings.git = c_settings.git.with_deadline(
        Deadline::after(Duration::from_secs(30)),
        Arc::clone(&cancel),
    );
    let store = BoardStore::open_alias(Arc::new(c_settings), "company").unwrap();
    let err = exchange_board(
        &store,
        &mut CancellingValidator(cancel),
        None,
        Deadline::Never,
    )
    .unwrap_err();
    assert_eq!(err.publication, BoardPublication::Confirmed);
    assert!(err.error.interrupted(), "{}", err.error);

    let cancel2 = Arc::new(Cancel::new().unwrap());
    let mut c_settings2 = (*settings).clone();
    c_settings2.git = c_settings2.git.with_deadline(
        Deadline::after(Duration::from_secs(30)),
        Arc::clone(&cancel2),
    );
    let store2 = BoardStore::open_alias(Arc::new(c_settings2), "company").unwrap();
    let err2 = exchange_board(
        &store2,
        &mut CancellingErrValidator(cancel2),
        None,
        Deadline::Never,
    )
    .unwrap_err();
    assert_eq!(err2.publication, BoardPublication::Confirmed);
    assert!(err2.error.interrupted(), "{}", err2.error);

    let raw_io = std::io::Error::from_raw_os_error(13);
    let expected = IoError::at(&raw_io, Path::new("/tmp/reg"));
    let expected_strerror = expected.strerror.clone();
    let hinted = attach_created_board_hint(beadroll_store::Error::Io(expected), DEFAULT_BOARD_REF);
    assert_eq!(hinted.code(), Code::Io);
    assert_eq!(hinted.os_error(), Some(expected_strerror.as_str()));
    assert!(hinted.to_string().contains("bead board join"), "{hinted}");
}
