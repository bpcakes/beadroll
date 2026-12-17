use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use beadroll_core::board::DEFAULT_BOARD_REF;
use beadroll_core::id::ReplicaId;
use beadroll_git::{Deadline, ObjectFormat};
use beadroll_store::{BoardMeta, ForceMode, ForgetTarget, forget_board, layout, leave_alias};
use beadroll_test_support::{
    Gate, plumbing_in, raw_tree_entry_literal, replace_loose_object, unpack_objects,
};

use super::tests_support::{
    TestDir, append_line, default_init_req, default_join_req, detached_settings, init_remote,
    init_sha1_checkout,
};
use super::*;
use crate::error::Error;

fn commit_replica_segments(
    remote: &Path,
    parent: &str,
    manifest_oid: &str,
    rep: ReplicaId,
    files: &[(&str, &str)],
    msg: &str,
) -> String {
    let mut rep_entries = String::new();
    for (name, blob_oid) in files {
        rep_entries.push_str(&format!("100644 blob {blob_oid}\t{name}\n"));
    }
    let rep_tree = plumbing_in(remote, &["mktree"], Some(rep_entries.as_bytes()));
    let events_tree = plumbing_in(
        remote,
        &["mktree"],
        Some(format!("040000 tree {}\t{rep}\n", rep_tree.trim()).as_bytes()),
    );
    let root_tree = plumbing_in(
        remote,
        &["mktree"],
        Some(
            format!(
                "040000 tree {}\tevents\n100644 blob {manifest_oid}\tmanifest.json\n",
                events_tree.trim()
            )
            .as_bytes(),
        ),
    );
    let commit = plumbing_in(
        remote,
        &["commit-tree", root_tree.trim(), "-p", parent, "-m", msg],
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
fn deleted_or_replaced_remote_ref_invalidates_published_state_and_blocks_safe_forget() {
    let dir = TestDir::new();
    let root = dir.path();
    let checkout = init_sha1_checkout(root);
    let remote = init_remote(root, "origin", ObjectFormat::Sha1);
    let other_remote = init_remote(root, "other", ObjectFormat::Sha1);
    let home_a = root.join("home-a");
    let home_b = root.join("home-b");
    let home_other = root.join("home-other");
    let settings_a = detached_settings(&home_a, &checkout, None);
    let settings_b = detached_settings(&home_b, &checkout, None);
    let settings_other = detached_settings(&home_other, &checkout, None);

    let init = init_board(
        Arc::clone(&settings_a),
        default_init_req(&remote, &checkout),
    )
    .unwrap();
    let join_b = join_board(
        Arc::clone(&settings_b),
        default_join_req(&remote, &checkout),
    )
    .unwrap();
    append_line(&init.store, r#"{"v":2,"id":"only-a"}"#);
    exchange_board(&init.store, &mut NoopBoardValidator, None, Deadline::Never).unwrap();
    append_line(&join_b.store, r#"{"v":2,"id":"only-b"}"#);
    exchange_board(
        &join_b.store,
        &mut NoopBoardValidator,
        None,
        Deadline::Never,
    )
    .unwrap();

    // 1. Remote ref deleted -> pull_board returns ManifestMissing AND clears published_state.
    plumbing_in(&remote, &["update-ref", "-d", DEFAULT_BOARD_REF], None);
    let err_del = pull_board(&init.store, &mut NoopBoardValidator, Deadline::Never).unwrap_err();
    assert!(matches!(err_del, Error::ManifestMissing(_)), "{err_del}");
    assert!(
        forget_board(
            &settings_a,
            ForgetTarget::Alias("company"),
            ForceMode::Safe,
            Deadline::Never,
            None,
        )
        .is_err()
    );

    // 2. Remote ref replaced with another board's commit -> exchange_board returns
    // WorkspaceMismatch AND clears published_state so safe forget is refused.
    let other_init = init_board(
        Arc::clone(&settings_other),
        default_init_req(&other_remote, &checkout),
    )
    .unwrap();
    plumbing_in(
        &remote,
        &[
            "fetch",
            other_remote.to_str().unwrap(),
            &format!("{DEFAULT_BOARD_REF}:{DEFAULT_BOARD_REF}"),
        ],
        None,
    );
    let err_rep = exchange_board(
        &join_b.store,
        &mut NoopBoardValidator,
        None,
        Deadline::Never,
    )
    .unwrap_err();
    assert!(
        matches!(err_rep.error, Error::WorkspaceMismatch { .. }),
        "{} (other={})",
        err_rep.error,
        other_init.binding.workspace
    );
    assert!(
        forget_board(
            &settings_b,
            ForgetTarget::Alias("company"),
            ForceMode::Safe,
            Deadline::Never,
            None,
        )
        .is_err()
    );
}

#[test]
fn rebind_and_reattach_never_restore_obsolete_published_state_across_rollback_races() {
    let dir = TestDir::new();
    let root = dir.path();
    let checkout = init_sha1_checkout(root);
    let remote = init_remote(root, "origin", ObjectFormat::Sha1);
    let home = root.join("home");
    let settings = detached_settings(&home, &checkout, None);

    let init = init_board(Arc::clone(&settings), default_init_req(&remote, &checkout)).unwrap();
    let pre_a = init.tip.clone();
    append_line(&init.store, r#"{"v":2,"id":"only-surviving"}"#);
    exchange_board(&init.store, &mut NoopBoardValidator, None, Deadline::Never).unwrap();

    // 1. Rebind started after staged fetch sees A, while remote is rolled back and replaced with
    // a divergent own-replica segment B (and prior published_state was already cleared): rebind
    // installs empty published_state, never restoring A.
    let gate = Gate::from_path(root.join("rebind-empty"));
    let fp = gate.at("fetch.fetched");
    let settings_rebind = detached_settings(&home, &checkout, Some(&fp));
    let remote_str = remote.to_str().unwrap().to_owned();
    let cwd_bg = checkout.clone();
    let done = Arc::new(AtomicBool::new(false));
    let done_bg = Arc::clone(&done);
    let rebind_thread = std::thread::spawn(move || {
        let res = rebind_board(
            settings_rebind,
            BoardRebindRequest {
                alias: "company".to_owned(),
                new_remote: remote_str,
                caller_cwd: cwd_bg,
                ssh_command: SshCommandUpdate::Keep,
                force: ForceMode::Safe,
                lock_deadline: Deadline::Never,
            },
        );
        done_bg.store(true, Ordering::SeqCst);
        res
    });
    gate.meet(&|| done.load(Ordering::SeqCst), || {
        let manifest_oid = plumbing_in(
            &remote,
            &["rev-parse", &format!("{pre_a}:manifest.json")],
            None,
        );
        let div_blob = plumbing_in(
            &remote,
            &["hash-object", "-w", "--stdin"],
            Some(b"{\"v\":2,\"id\":\"div\"}\n"),
        );
        commit_replica_segments(
            &remote,
            pre_a.as_str(),
            manifest_oid.trim(),
            init.binding.replica,
            &[("000001.jsonl", div_blob.trim())],
            "div",
        );
        let err = pull_board(&init.store, &mut NoopBoardValidator, Deadline::Never).unwrap_err();
        assert!(matches!(err, Error::JournalFork(_)), "{err}");
    })
    .expect("rebind thread missed gate");
    rebind_thread.join().unwrap().unwrap();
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

    // 2. Retained-store reattach whose post-attach pull fails with RemoteUnreachable installs
    // empty published_state so safe forget is refused even if staged fetch saw an older tip.
    leave_alias(&settings, "company", Deadline::Never, None).unwrap();
    let fp_reattach = detached_settings(
        &home,
        &checkout,
        Some("fetch.result@nth(2)=error(REMOTE_UNREACHABLE)"),
    );
    let reattached = join_board(
        Arc::clone(&fp_reattach),
        default_join_req(&remote, &checkout),
    )
    .unwrap();
    assert!(reattached.reattached);
    assert!(!reattached.warnings.is_empty());
    let reattached_pub = BoardMeta::read(reattached.store.dir())
        .unwrap()
        .published_state
        .unwrap();
    assert!(reattached_pub.matches_binding(&reattached.binding));
    assert!(reattached_pub.segments.is_empty());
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
}

#[test]
fn mixed_missing_lower_segment_and_noncanonical_events_mode_return_remote_damaged() {
    let dir = TestDir::new();
    let root = dir.path();
    let checkout = init_sha1_checkout(root);
    let remote = init_remote(root, "origin", ObjectFormat::Sha1);
    let settings = detached_settings(&root.join("home"), &checkout, None);

    let init = init_board(Arc::clone(&settings), default_init_req(&remote, &checkout)).unwrap();
    let manifest_oid = plumbing_in(
        &remote,
        &["rev-parse", &format!("{}:manifest.json", init.tip)],
        None,
    );
    let blob = plumbing_in(
        &remote,
        &["hash-object", "-w", "--stdin"],
        Some(b"{\"v\":2,\"id\":\"seg\"}\n"),
    );
    let foreign = ReplicaId::parse("deadbeef").unwrap();
    let fdir = init.store.dir().join("events").join(foreign.as_str());
    std::fs::create_dir_all(&fdir).unwrap();
    for seg in [
        "000001.jsonl",
        "000002.jsonl",
        "000003.jsonl",
        "000004.jsonl",
    ] {
        std::fs::write(fdir.join(seg), "{\"v\":2,\"id\":\"seg\"}\n").unwrap();
    }
    let c1 = commit_replica_segments(
        &remote,
        init.tip.as_str(),
        manifest_oid.trim(),
        foreign,
        &[
            ("000002.jsonl", blob.trim()),
            ("000003.jsonl", blob.trim()),
            ("000005.jsonl", blob.trim()),
        ],
        "missing lower plus higher fork",
    );
    let mixed_err = pull_board(&init.store, &mut NoopBoardValidator, Deadline::Never).unwrap_err();
    assert!(matches!(mixed_err, Error::RemoteDamaged(_)), "{mixed_err}");
    assert!(fdir.join("000001.jsonl").exists());
    assert!(fdir.join("000004.jsonl").exists());

    // Noncanonical subtree mode 40755 on events/<replica> must be rejected as RemoteDamaged.
    let rep_tree = plumbing_in(
        &remote,
        &["mktree"],
        Some(format!("100644 blob {}\t000001.jsonl\n", blob.trim()).as_bytes()),
    );
    let raw_events = raw_tree_entry_literal("40755", foreign.as_str().as_bytes(), rep_tree.trim());
    let events_oid = plumbing_in(
        &remote,
        &["hash-object", "-w", "-t", "tree", "--literally", "--stdin"],
        Some(&raw_events),
    );
    let root_tree = plumbing_in(
        &remote,
        &["mktree"],
        Some(
            format!(
                "040000 tree {}\tevents\n100644 blob {}\tmanifest.json\n",
                events_oid.trim(),
                manifest_oid.trim()
            )
            .as_bytes(),
        ),
    );
    let bad_mode_commit = plumbing_in(
        &remote,
        &[
            "commit-tree",
            root_tree.trim(),
            "-p",
            &c1,
            "-m",
            "mode 40755",
        ],
        None,
    );
    plumbing_in(
        &remote,
        &["update-ref", DEFAULT_BOARD_REF, bad_mode_commit.trim()],
        None,
    );
    let mode_err = pull_board(&init.store, &mut NoopBoardValidator, Deadline::Never).unwrap_err();
    assert!(matches!(mode_err, Error::RemoteDamaged(_)), "{mode_err}");
}

#[test]
fn packed_refs_config_lock_fetch_ref_oversized_commit_and_symlink_cache_self_heal() {
    let dir = TestDir::new();
    let root = dir.path();
    let checkout = init_sha1_checkout(root);
    let remote = init_remote(root, "origin", ObjectFormat::Sha1);
    let sentinel = init_remote(root, "sentinel", ObjectFormat::Sha1);
    let home = root.join("home");
    let settings = detached_settings(&home, &checkout, Some("fetch.retry@always=skip"));

    let init = init_board(Arc::clone(&settings), default_init_req(&remote, &checkout)).unwrap();
    pull_board(&init.store, &mut NoopBoardValidator, Deadline::Never).unwrap();
    let sync_git = init.store.sync_git_dir();

    // 1. Corrupt packed-refs self-heals via rebuild.
    std::fs::write(
        sync_git.join("packed-refs"),
        b"not-a-valid-packed-refs-line\n",
    )
    .unwrap();
    let p_packed = pull_board(&init.store, &mut NoopBoardValidator, Deadline::Never).unwrap();
    assert!(p_packed.rebuilt.is_some());

    // 2. Stranded sync.git/config.lock self-heals via rebuild.
    std::fs::write(sync_git.join("config.lock"), b"stale").unwrap();
    let p_cfg = pull_board(&init.store, &mut NoopBoardValidator, Deadline::Never).unwrap();
    assert!(p_cfg.rebuilt.is_some());

    // 3. Dangling refs/beads/fetch/* ref self-heals after exhausting transient retries.
    let fetch_ref = sync_git.join("refs/beads/fetch/1-0badc0de");
    std::fs::create_dir_all(fetch_ref.parent().unwrap()).unwrap();
    std::fs::write(&fetch_ref, format!("{}\n", "11".repeat(20))).unwrap();
    let p_fetch = pull_board(&init.store, &mut NoopBoardValidator, Deadline::Never).unwrap();
    assert!(p_fetch.rebuilt.is_some());

    // 4. Oversized (>4 MiB) corrupt commit object replacing loose tip rebuilds sync.git.
    unpack_objects(&sync_git);
    let empty_tree = plumbing_in(&sync_git, &["mktree"], Some(b""));
    let big_commit_msg = "X".repeat(4 * 1024 * 1024 + 4096);
    let big_commit_body = format!(
        "tree {}\nauthor a <a@a> 0 +0000\ncommitter a <a@a> 0 +0000\n\n{big_commit_msg}\n",
        empty_tree.trim()
    );
    let big_commit_oid = plumbing_in(
        &sync_git,
        &["hash-object", "-w", "-t", "commit", "--stdin"],
        Some(big_commit_body.as_bytes()),
    );
    replace_loose_object(&sync_git, init.tip.as_str(), big_commit_oid.trim());
    let p_big = pull_board(&init.store, &mut NoopBoardValidator, Deadline::Never).unwrap();
    assert!(p_big.rebuilt.is_some());

    // 5. Symlinked sync.git pointing to another repo is quarantined without mutating target.
    let sentinel_cfg_before = std::fs::read(sentinel.join("config")).unwrap();
    std::fs::remove_dir_all(&sync_git).unwrap();
    std::os::unix::fs::symlink(&sentinel, &sync_git).unwrap();
    let p_sym = pull_board(&init.store, &mut NoopBoardValidator, Deadline::Never).unwrap();
    assert!(p_sym.rebuilt.is_some());
    assert!(
        std::fs::symlink_metadata(&sync_git)
            .unwrap()
            .file_type()
            .is_dir()
    );
    assert_eq!(
        std::fs::read(sentinel.join("config")).unwrap(),
        sentinel_cfg_before
    );
    assert!(!sentinel.join("refs/beads/remote").exists());
}

#[test]
fn segment_metadata_error_never_overwrites_and_unwritable_fetch_ref_preserves_dirty() {
    let dir = TestDir::new();
    let root = dir.path();
    let checkout = init_sha1_checkout(root);
    let remote = init_remote(root, "origin", ObjectFormat::Sha1);
    let home = root.join("home");
    let settings = detached_settings(&home, &checkout, None);

    let init = init_board(Arc::clone(&settings), default_init_req(&remote, &checkout)).unwrap();
    append_line(&init.store, r#"{"v":2,"id":"base-a"}"#);
    exchange_board(&init.store, &mut NoopBoardValidator, None, Deadline::Never).unwrap();
    append_line(&init.store, r#"{"v":2,"id":"local-x"}"#);

    // 1. Make events/<own> unreadable (EACCES on symlink_metadata): merge must return Io and
    // NEVER treat the segment as missing or overwrite local A+X with remote A.
    let own_dir = init
        .store
        .dir()
        .join("events")
        .join(init.binding.replica.as_str());
    let seg_path = own_dir.join("000001.jsonl");
    let before = std::fs::read(&seg_path).unwrap();
    std::fs::set_permissions(&own_dir, std::fs::Permissions::from_mode(0o000)).unwrap();
    let merge_res = pull_board(&init.store, &mut NoopBoardValidator, Deadline::Never);
    std::fs::set_permissions(&own_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    let merge_err = merge_res.unwrap_err();
    assert!(
        matches!(merge_err, Error::Store(beadroll_store::Error::Io(_))),
        "{merge_err}"
    );
    assert_eq!(std::fs::read(&seg_path).unwrap(), before);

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
}
