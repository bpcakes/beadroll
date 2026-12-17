use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::Path;
use std::sync::Arc;

use beadroll_core::board::{BOARD_KIND_CURRENT, DEFAULT_BOARD_PREFIX, DEFAULT_BOARD_REF};
use beadroll_core::id::ReplicaId;
use beadroll_core::journal::JournalOrder;
use beadroll_git::{Deadline, MAX_TREE_ENTRIES, MAX_TREE_PATH_BYTES, ObjectFormat, Oid, RootEntry};
use beadroll_test_support::{git_command, plumbing_in, replace_loose_object, unpack_objects};

use super::tests_support::{
    TestDir, append_line, default_init_req, default_join_req, detached_settings, init_remote,
    init_sha1_checkout, remote_tip,
};
use super::*;
use crate::error::Error;
use crate::link::check_publish_tree_budget_with_extras;

#[test]
fn sha256_init_head_only_remote_join_and_sync_git_rebuild_work_from_sha1_checkout() {
    let dir = TestDir::new();
    let root = dir.path();
    let sha1_checkout = init_sha1_checkout(root);

    let empty_sha256 = init_remote(root, "empty", ObjectFormat::Sha256);
    let settings_hint = detached_settings(&root.join("home-hint"), &sha1_checkout, None);
    let err = init_board(
        Arc::clone(&settings_hint),
        default_init_req(&empty_sha256, &sha1_checkout),
    )
    .unwrap_err();
    assert!(
        err.to_string().contains("--object-format sha256"),
        "expected sha256 hint, got: {err}"
    );
    let mut explicit_req = default_init_req(&empty_sha256, &sha1_checkout);
    explicit_req.object_format = Some(ObjectFormat::Sha256);
    let explicit_init = init_board(Arc::clone(&settings_hint), explicit_req).unwrap();
    assert_eq!(explicit_init.binding.object_format, ObjectFormat::Sha256);

    // HEAD-only SHA-256 remote (no refs/heads/*, only detached HEAD) auto-detects SHA-256!
    let head_only_dir = root.join("head-only");
    std::fs::create_dir_all(&head_only_dir).unwrap();
    let head_only_remote = init_remote(&head_only_dir, "head-only", ObjectFormat::Sha256);
    let empty_tree = plumbing_in(&head_only_remote, &["mktree"], Some(b""));
    let seed_commit = plumbing_in(
        &head_only_remote,
        &["commit-tree", empty_tree.trim(), "-m", "head-only seed"],
        None,
    );
    plumbing_in(
        &head_only_remote,
        &["update-ref", "--no-deref", "HEAD", seed_commit.trim()],
        None,
    );
    assert!(
        plumbing_in(
            &head_only_remote,
            &["ls-remote", "--refs", head_only_remote.to_str().unwrap()],
            None
        )
        .trim()
        .is_empty()
    );

    let settings_a = detached_settings(&root.join("home-a"), &sha1_checkout, None);
    let settings_b = detached_settings(&root.join("home-b"), &sha1_checkout, None);
    let init_a = init_board(
        Arc::clone(&settings_a),
        default_init_req(&head_only_remote, &sha1_checkout),
    )
    .unwrap();
    assert_eq!(init_a.binding.object_format, ObjectFormat::Sha256);

    let join_b = join_board(
        Arc::clone(&settings_b),
        default_join_req(&head_only_remote, &sha1_checkout),
    )
    .unwrap();
    assert_eq!(join_b.binding.object_format, ObjectFormat::Sha256);

    append_line(&init_a.store, r#"{"v":2,"id":"sha256-msg"}"#);
    exchange_board(
        &init_a.store,
        &mut NoopBoardValidator,
        None,
        Deadline::Never,
    )
    .unwrap();

    let sync_git_b = join_b.store.sync_git_dir();
    unpack_objects(&sync_git_b);
    let decoy = plumbing_in(
        &sync_git_b,
        &["hash-object", "-w", "--stdin"],
        Some(b"corrupt\n"),
    );
    replace_loose_object(&sync_git_b, join_b.tip.as_str(), &decoy);

    let pulled = pull_board(&join_b.store, &mut NoopBoardValidator, Deadline::Never).unwrap();
    assert!(pulled.rebuilt.is_some());
    assert_eq!(pulled.pulled, 1);
    let rebuilt_fmt = plumbing_in(&sync_git_b, &["rev-parse", "--show-object-format"], None);
    assert_eq!(rebuilt_fmt.trim(), "sha256");
}

fn plant_additive_remote_commit(
    remote: &Path,
    workspace: &str,
    tip0: &Oid,
) -> (String, String, String) {
    let events_oid = plumbing_in(remote, &["rev-parse", &format!("{tip0}:events")], None);
    let additive_manifest = format!(
        "{{\"big_int\": 18446744073709551617, \"extra_flag\": true, \"format\": 2, \
         \"kind\": \"{BOARD_KIND_CURRENT}\", \"prefix\": \"{DEFAULT_BOARD_PREFIX}\", \
         \"workspace\": \"{workspace}\"}}\n"
    );
    let manifest_oid = plumbing_in(
        remote,
        &["hash-object", "-w", "--stdin"],
        Some(additive_manifest.as_bytes()),
    );
    let extra_blob = plumbing_in(
        remote,
        &["hash-object", "-w", "--stdin"],
        Some(b"hello-extra\n"),
    );
    let nested_tree = plumbing_in(
        remote,
        &["mktree"],
        Some(format!("100644 blob {}\tnested.bin\n", extra_blob.trim()).as_bytes()),
    );
    let mut root_z = Vec::new();
    root_z.extend_from_slice(format!("040000 tree {}\tevents\0", events_oid.trim()).as_bytes());
    root_z.extend_from_slice(format!("040000 tree {}\textra-dir\0", nested_tree.trim()).as_bytes());
    root_z.extend_from_slice(
        format!("100644 blob {}\tmanifest.json\0", manifest_oid.trim()).as_bytes(),
    );
    root_z.extend_from_slice(format!("100644 blob {}\t", extra_blob.trim()).as_bytes());
    root_z.extend_from_slice(b"raw-\xff-entry\0");
    let root_tree = plumbing_in(remote, &["mktree", "-z"], Some(&root_z));
    let commit = plumbing_in(
        remote,
        &[
            "commit-tree",
            root_tree.trim(),
            "-p",
            tip0.as_str(),
            "-m",
            "future client additive manifest and extra entries",
        ],
        None,
    );
    plumbing_in(
        remote,
        &[
            "update-ref",
            DEFAULT_BOARD_REF,
            commit.trim(),
            tip0.as_str(),
        ],
        None,
    );
    (
        commit.trim().to_owned(),
        manifest_oid.trim().to_owned(),
        extra_blob.trim().to_owned(),
    )
}

#[test]
fn additive_manifest_over_u64_and_unknown_top_level_tree_entries_are_preserved() {
    let dir = TestDir::new();
    let root = dir.path();
    let checkout = init_sha1_checkout(root);
    let remote = init_remote(root, "origin", ObjectFormat::Sha1);
    let settings = detached_settings(&root.join("home"), &checkout, None);

    let init = init_board(Arc::clone(&settings), default_init_req(&remote, &checkout)).unwrap();
    let tip0 = remote_tip(&remote, DEFAULT_BOARD_REF).unwrap();
    let (additive_commit, manifest_oid, extra_blob) =
        plant_additive_remote_commit(&remote, &init.binding.workspace, &tip0);

    let unchanged =
        exchange_board(&init.store, &mut NoopBoardValidator, None, Deadline::Never).unwrap();
    assert_eq!(unchanged.tip.as_str(), additive_commit);
    assert_eq!(unchanged.pushed, 0);

    append_line(&init.store, r#"{"v":2,"id":"keep-additive"}"#);
    let synced =
        exchange_board(&init.store, &mut NoopBoardValidator, None, Deadline::Never).unwrap();
    assert_eq!(synced.pushed, 1);
    assert_ne!(synced.tip.as_str(), additive_commit);

    let new_manifest_oid = plumbing_in(
        &remote,
        &["rev-parse", &format!("{}:manifest.json", synced.tip)],
        None,
    );
    assert_eq!(new_manifest_oid.trim(), manifest_oid);
    let new_manifest_bytes = plumbing_in(
        &remote,
        &["cat-file", "blob", &format!("{}:manifest.json", synced.tip)],
        None,
    );
    assert!(new_manifest_bytes.contains("18446744073709551617"));
    let new_nested = plumbing_in(
        &remote,
        &["rev-parse", &format!("{}:extra-dir/nested.bin", synced.tip)],
        None,
    );
    assert_eq!(new_nested.trim(), extra_blob);
    let ls_root = git_command()
        .arg("--git-dir")
        .arg(&remote)
        .args(["ls-tree", "-z", synced.tip.as_str()])
        .output()
        .unwrap();
    assert!(ls_root.status.success());
    assert!(ls_root.stdout.windows(12).any(|w| w == b"raw-\xff-entry\0"));
}

#[test]
fn carried_forward_subtree_budgets_reject_oversized_entries_and_path_bytes() {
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
}

fn loose_object_path(git_dir: &Path, oid: &str) -> std::path::PathBuf {
    git_dir.join("objects").join(&oid[..2]).join(&oid[2..])
}

fn decode_hex(hex: &str) -> Vec<u8> {
    (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
        .collect()
}

#[test]
fn missing_or_emptied_manifest_blob_and_root_tree_rebuild_instead_of_manifest_missing() {
    let dir = TestDir::new();
    let root = dir.path();
    let checkout = init_sha1_checkout(root);
    let remote = init_remote(root, "origin", ObjectFormat::Sha1);
    let settings = detached_settings(&root.join("home"), &checkout, None);

    let init = init_board(Arc::clone(&settings), default_init_req(&remote, &checkout)).unwrap();
    let tip = init.tip.as_str();
    let manifest_oid = plumbing_in(
        &remote,
        &["rev-parse", &format!("{tip}:manifest.json")],
        None,
    );
    let manifest_oid = manifest_oid.trim();
    let root_tree = plumbing_in(&remote, &["rev-parse", &format!("{tip}^{{tree}}")], None);
    let root_tree = root_tree.trim();

    let sync_git = init.store.sync_git_dir();
    unpack_objects(&sync_git);
    std::fs::remove_file(loose_object_path(&sync_git, manifest_oid)).unwrap();
    let p1 = pull_board(&init.store, &mut NoopBoardValidator, Deadline::Never).unwrap();
    assert!(p1.rebuilt.is_some());

    unpack_objects(&sync_git);
    let manifest_file = loose_object_path(&sync_git, manifest_oid);
    std::fs::remove_file(&manifest_file).unwrap();
    std::fs::write(&manifest_file, b"").unwrap();
    let p2 = pull_board(&init.store, &mut NoopBoardValidator, Deadline::Never).unwrap();
    assert!(p2.rebuilt.is_some());

    unpack_objects(&sync_git);
    std::fs::remove_file(loose_object_path(&sync_git, root_tree)).unwrap();
    let p3 = pull_board(&init.store, &mut NoopBoardValidator, Deadline::Never).unwrap();
    assert!(p3.rebuilt.is_some());
}

#[test]
fn duplicate_manifest_root_entry_is_rejected_as_remote_damaged_before_merge() {
    let dir = TestDir::new();
    let root = dir.path();
    let checkout = init_sha1_checkout(root);
    let remote = init_remote(root, "origin", ObjectFormat::Sha1);
    let settings = detached_settings(&root.join("home"), &checkout, None);

    let init = init_board(Arc::clone(&settings), default_init_req(&remote, &checkout)).unwrap();
    let tip0 = init.tip.as_str();
    let events_oid = plumbing_in(&remote, &["rev-parse", &format!("{tip0}:events")], None);
    let good_oid = plumbing_in(
        &remote,
        &["rev-parse", &format!("{tip0}:manifest.json")],
        None,
    );
    let evil_manifest = format!(
        "{{\"format\": 2, \"kind\": \"{BOARD_KIND_CURRENT}\", \
         \"prefix\": \"{DEFAULT_BOARD_PREFIX}\", \"workspace\": \"board-evil00000001\"}}\n"
    );
    let evil_oid = plumbing_in(
        &remote,
        &["hash-object", "-w", "--stdin"],
        Some(evil_manifest.as_bytes()),
    );

    let mut raw_tree = Vec::new();
    raw_tree.extend_from_slice(b"40000 events\0");
    raw_tree.extend_from_slice(&decode_hex(events_oid.trim()));
    raw_tree.extend_from_slice(b"100644 manifest.json\0");
    raw_tree.extend_from_slice(&decode_hex(good_oid.trim()));
    raw_tree.extend_from_slice(b"100644 manifest.json\0");
    raw_tree.extend_from_slice(&decode_hex(evil_oid.trim()));
    let bad_tree = plumbing_in(
        &remote,
        &["hash-object", "-t", "tree", "-w", "--stdin", "--literally"],
        Some(&raw_tree),
    );
    let bad_commit = plumbing_in(
        &remote,
        &[
            "commit-tree",
            bad_tree.trim(),
            "-p",
            tip0,
            "-m",
            "dup manifest",
        ],
        None,
    );
    plumbing_in(
        &remote,
        &["update-ref", DEFAULT_BOARD_REF, bad_commit.trim(), tip0],
        None,
    );

    let err = pull_board(&init.store, &mut NoopBoardValidator, Deadline::Never).unwrap_err();
    assert!(matches!(err, Error::RemoteDamaged(_)), "{err}");
    let ex_err =
        exchange_board(&init.store, &mut NoopBoardValidator, None, Deadline::Never).unwrap_err();
    assert!(
        matches!(ex_err.error, Error::RemoteDamaged(_)),
        "{:?}",
        ex_err.error
    );
    assert_eq!(
        remote_tip(&remote, DEFAULT_BOARD_REF).unwrap().as_str(),
        bad_commit.trim()
    );
}

fn count_loose_objects(git_dir: &Path) -> usize {
    let mut count = 0;
    let Ok(entries) = std::fs::read_dir(git_dir.join("objects")) else {
        return 0;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if name.len() == 2
            && name.bytes().all(|b| b.is_ascii_hexdigit())
            && let Ok(sub) = std::fs::read_dir(entry.path())
        {
            count += sub.flatten().count();
        }
    }
    count
}

#[test]
fn pull_only_keeps_packfiles_under_unpack_limit_and_detects_format_mismatch_and_bad_ssh() {
    let dir = TestDir::new();
    let root = dir.path();
    let checkout = init_sha1_checkout(root);
    let remote = init_remote(root, "origin", ObjectFormat::Sha1);
    let home_a = root.join("home-a");
    let home_b = root.join("home-b");
    let settings_a = detached_settings(&home_a, &checkout, None);

    let mut bad_ssh = default_init_req(&remote, &checkout);
    bad_ssh.ssh_command = Some(String::new());
    assert!(matches!(
        init_board(Arc::clone(&settings_a), bad_ssh),
        Err(Error::Store(beadroll_store::Error::Config(_)))
    ));
    assert_eq!(remote_tip(&remote, DEFAULT_BOARD_REF), None);

    let init_a = init_board(
        Arc::clone(&settings_a),
        default_init_req(&remote, &checkout),
    )
    .unwrap();
    let mut vars_b = detached_settings(&home_b, &checkout, None)
        .git
        .vars()
        .clone();
    vars_b.insert(
        OsString::from("GIT_CONFIG_PARAMETERS"),
        OsString::from("'fetch.unpackLimit=100'"),
    );
    let mut base_b = (*detached_settings(&home_b, &checkout, None)).clone();
    base_b.git = base_b.git.with_vars(vars_b).unwrap();
    let settings_b = Arc::new(base_b);
    let join_b = join_board(
        Arc::clone(&settings_b),
        default_join_req(&remote, &checkout),
    )
    .unwrap();

    append_line(&init_a.store, r#"{"v":2,"id":"pack-only"}"#);
    exchange_board(
        &init_a.store,
        &mut NoopBoardValidator,
        None,
        Deadline::Never,
    )
    .unwrap();
    pull_board(&join_b.store, &mut NoopBoardValidator, Deadline::Never).unwrap();
    assert_eq!(count_loose_objects(&join_b.store.sync_git_dir()), 0);

    std::fs::remove_dir_all(&remote).unwrap();
    let remote_256 = init_remote(root, "origin-256", ObjectFormat::Sha256);
    let empty_tree = plumbing_in(&remote_256, &["mktree"], Some(b""));
    let seed_commit = plumbing_in(
        &remote_256,
        &["commit-tree", empty_tree.trim(), "-m", "sha256 seed"],
        None,
    );
    plumbing_in(
        &remote_256,
        &["update-ref", DEFAULT_BOARD_REF, seed_commit.trim()],
        None,
    );
    std::fs::rename(&remote_256, &remote).unwrap();
    let fmt_err = pull_board(&join_b.store, &mut NoopBoardValidator, Deadline::Never).unwrap_err();
    assert!(
        matches!(fmt_err, Error::Store(beadroll_store::Error::Config(_))),
        "expected Config on object-format mismatch, got: {fmt_err}"
    );
}
