use std::collections::BTreeMap;
use std::sync::Arc;

use beadroll_core::board::DEFAULT_BOARD_REF;
use beadroll_core::id::ReplicaId;
use beadroll_core::journal::JournalOrder;
use beadroll_git::{
    Deadline, MAX_TREE_ENTRIES, MAX_TREE_PATH_BYTES, MAX_TREE_RAW_BYTES, ObjectFormat, Oid,
    RootEntry,
};
use beadroll_store::{ForceMode, ForgetTarget, forget_board};
use beadroll_test_support::{
    plumbing_in, raw_tree_entry_literal, replace_loose_object, unpack_objects,
};

use super::tests_support::{
    TestDir, append_line, default_init_req, detached_settings, init_remote, init_sha1_checkout,
};
use super::*;
use crate::error::Error;
use crate::link::check_publish_tree_budget_with_extras;

#[test]
fn oversized_corrupt_cached_subtree_self_heals_via_sync_git_rebuild() {
    let dir = TestDir::new();
    let root = dir.path();
    let checkout = init_sha1_checkout(root);
    let remote = init_remote(root, "origin", ObjectFormat::Sha1);
    let home = root.join("home");
    let settings = detached_settings(&home, &checkout, None);

    let init = init_board(Arc::clone(&settings), default_init_req(&remote, &checkout)).unwrap();
    append_line(&init.store, r#"{"v":2,"id":"oversized-subtree-check"}"#);
    let ex = exchange_board(&init.store, &mut NoopBoardValidator, None, Deadline::Never).unwrap();

    let sync_git = init.store.sync_git_dir();
    unpack_objects(&sync_git);
    let rep_tree = plumbing_in(
        &sync_git,
        &[
            "rev-parse",
            &format!("{}:events/{}", ex.tip, init.binding.replica),
        ],
        None,
    );
    let oversized = vec![0u8; 97 * 1024 * 1024];
    let big_oid = plumbing_in(
        &sync_git,
        &["hash-object", "-w", "-t", "blob", "--stdin"],
        Some(&oversized),
    );
    replace_loose_object(&sync_git, rep_tree.trim(), big_oid.trim());
    let healed = pull_board(&init.store, &mut NoopBoardValidator, Deadline::Never).unwrap();
    assert!(healed.rebuilt.is_some());
}

#[test]
fn authentic_oversized_non_tree_subtree_returns_remote_damaged_and_blocks_safe_forget() {
    let dir = TestDir::new();
    let root = dir.path();
    let checkout = init_sha1_checkout(root);
    let remote = init_remote(root, "origin", ObjectFormat::Sha1);
    let home = root.join("home");
    let settings = detached_settings(&home, &checkout, None);

    let init = init_board(Arc::clone(&settings), default_init_req(&remote, &checkout)).unwrap();
    append_line(&init.store, r#"{"v":2,"id":"before-oversized-nontree"}"#);
    exchange_board(&init.store, &mut NoopBoardValidator, None, Deadline::Never).unwrap();

    // Build a tree with an authentic >96 MiB blob listed at tree mode 40000 under events/.
    let sync_git = init.store.sync_git_dir();
    let manifest_oid = plumbing_in(
        &remote,
        &["rev-parse", &format!("{}:manifest.json", init.tip)],
        None,
    );
    let big_blob = vec![0u8; 97 * 1024 * 1024];
    let blob_oid = plumbing_in(
        &remote,
        &["hash-object", "-w", "-t", "blob", "--stdin"],
        Some(&big_blob),
    );
    let sync_blob = plumbing_in(
        &sync_git,
        &["hash-object", "-w", "-t", "blob", "--stdin"],
        Some(&big_blob),
    );
    assert_eq!(sync_blob.trim(), blob_oid.trim());
    let ev_raw = raw_tree_entry_literal(
        "40000",
        init.binding.replica.as_str().as_bytes(),
        blob_oid.trim(),
    );
    let ev_oid = plumbing_in(
        &remote,
        &["hash-object", "-w", "-t", "tree", "--literally", "--stdin"],
        Some(&ev_raw),
    );
    let _ = plumbing_in(
        &sync_git,
        &["hash-object", "-w", "-t", "tree", "--literally", "--stdin"],
        Some(&ev_raw),
    );
    let mut root_raw = raw_tree_entry_literal("40000", b"events", ev_oid.trim());
    root_raw.extend_from_slice(&raw_tree_entry_literal(
        "100644",
        b"manifest.json",
        manifest_oid.trim(),
    ));
    let root_oid = plumbing_in(
        &remote,
        &["hash-object", "-w", "-t", "tree", "--literally", "--stdin"],
        Some(&root_raw),
    );
    let _ = plumbing_in(
        &sync_git,
        &["hash-object", "-w", "-t", "tree", "--literally", "--stdin"],
        Some(&root_raw),
    );
    let commit_raw = format!(
        "tree {}\nparent {}\nauthor a <a@a> 0 +0000\ncommitter a <a@a> 0 +0000\n\noversized non-tree\n",
        root_oid.trim(),
        init.tip
    );
    let bad_commit = plumbing_in(
        &remote,
        &["hash-object", "-w", "-t", "commit", "--stdin"],
        Some(commit_raw.as_bytes()),
    );
    let _ = plumbing_in(
        &sync_git,
        &["hash-object", "-w", "-t", "commit", "--stdin"],
        Some(commit_raw.as_bytes()),
    );
    plumbing_in(
        &remote,
        &["update-ref", DEFAULT_BOARD_REF, bad_commit.trim()],
        None,
    );
    plumbing_in(
        &sync_git,
        &["update-ref", "refs/beads/have-nontree", bad_commit.trim()],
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
fn authentic_oversized_blob_tip_returns_remote_damaged_and_blocks_safe_forget() {
    let dir = TestDir::new();
    let root = dir.path();
    let checkout = init_sha1_checkout(root);
    let remote = init_remote(root, "origin", ObjectFormat::Sha1);
    let home = root.join("home");
    let settings = detached_settings(&home, &checkout, None);

    let init = init_board(Arc::clone(&settings), default_init_req(&remote, &checkout)).unwrap();
    append_line(&init.store, r#"{"v":2,"id":"before-oversized-blob-tip"}"#);
    exchange_board(&init.store, &mut NoopBoardValidator, None, Deadline::Never).unwrap();

    // Point the remote board ref directly at an authentic >4 MiB blob (not a commit).
    let big_blob = vec![b'B'; 4 * 1024 * 1024 + 4096];
    let blob_oid = plumbing_in(
        &remote,
        &["hash-object", "-w", "-t", "blob", "--stdin"],
        Some(&big_blob),
    );
    plumbing_in(
        &remote,
        &["update-ref", DEFAULT_BOARD_REF, blob_oid.trim()],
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
fn carried_forward_subtree_budgets_reject_oversized_entries_path_and_raw_bytes() {
    let mut blobs = BTreeMap::new();
    blobs.insert(
        "events/0000ab01/000001.jsonl".to_owned(),
        Oid::parse(&"aa".repeat(20)).unwrap(),
    );
    let mut folders = BTreeMap::new();
    let rep = ReplicaId::parse("0000ab01").unwrap();
    let mut groups = BTreeMap::new();
    groups.insert(
        JournalOrder::Sequenced,
        vec![("000001.jsonl", blobs.values().next().unwrap())],
    );
    folders.insert(rep, groups);
    let huge_entries = [RootEntry {
        mode: 0o040000,
        name: b"huge".to_vec(),
        oid: Oid::parse(&"bb".repeat(20)).unwrap(),
        walked_entries: MAX_TREE_ENTRIES,
        walked_path_bytes: 100,
        walked_raw_bytes: 100,
    }];
    assert!(matches!(
        check_publish_tree_budget_with_extras(
            &blobs,
            &folders,
            &huge_entries,
            MAX_TREE_ENTRIES,
            MAX_TREE_PATH_BYTES
        ),
        Err(Error::Validation(_))
    ));
    let huge_path_bytes = [RootEntry {
        mode: 0o040000,
        name: b"huge".to_vec(),
        oid: Oid::parse(&"bb".repeat(20)).unwrap(),
        walked_entries: 2,
        walked_path_bytes: MAX_TREE_PATH_BYTES,
        walked_raw_bytes: 100,
    }];
    assert!(matches!(
        check_publish_tree_budget_with_extras(
            &blobs,
            &folders,
            &huge_path_bytes,
            MAX_TREE_ENTRIES,
            MAX_TREE_PATH_BYTES
        ),
        Err(Error::Validation(_))
    ));
    let huge_raw_bytes = [RootEntry {
        mode: 0o040000,
        name: b"padded".to_vec(),
        oid: Oid::parse(&"bb".repeat(20)).unwrap(),
        walked_entries: 2,
        walked_path_bytes: 100,
        walked_raw_bytes: MAX_TREE_RAW_BYTES - 1,
    }];
    assert!(matches!(
        check_publish_tree_budget_with_extras(
            &blobs,
            &folders,
            &huge_raw_bytes,
            MAX_TREE_ENTRIES,
            MAX_TREE_PATH_BYTES
        ),
        Err(Error::Validation(_))
    ));
}
