use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use beadroll_core::board::DEFAULT_BOARD_REF;
use beadroll_core::id::ReplicaId;
use beadroll_git::{Deadline, ObjectFormat, Oid};
use beadroll_store::{
    BoardBinding, ForceMode, ForgetTarget, PublishedState, Settings, UncertainPush, boards_root,
    forget_board, leave_alias,
};
use beadroll_test_support::{Gate, plumbing_in, replace_loose_object, unpack_objects};

use super::tests_support::{
    TestDir, append_line, default_init_req, default_join_req, detached_settings, init_remote,
    init_sha1_checkout, remote_tip,
};
use super::*;
use crate::error::Error;

fn decode_hex(hex: &str) -> Vec<u8> {
    (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
        .collect()
}

fn plant_remote_replica_segments(
    remote: &Path,
    parent_tip: &Oid,
    rep: ReplicaId,
    files: &[(&str, &[u8])],
) -> Oid {
    let manifest_oid = plumbing_in(
        remote,
        &["rev-parse", &format!("{parent_tip}:manifest.json")],
        None,
    );
    let mut rep_spec = String::new();
    for (name, bytes) in files {
        let blob = plumbing_in(remote, &["hash-object", "-w", "--stdin"], Some(bytes));
        rep_spec.push_str(&format!("100644 blob {}\t{name}\n", blob.trim()));
    }
    let rep_tree = plumbing_in(remote, &["mktree"], Some(rep_spec.as_bytes()));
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
                "040000 tree {}\tevents\n100644 blob {}\tmanifest.json\n",
                events_tree.trim(),
                manifest_oid.trim()
            )
            .as_bytes(),
        ),
    );
    let commit = plumbing_in(
        remote,
        &[
            "commit-tree",
            root_tree.trim(),
            "-p",
            parent_tip.as_str(),
            "-m",
            "plant segments",
        ],
        None,
    );
    plumbing_in(
        remote,
        &[
            "update-ref",
            DEFAULT_BOARD_REF,
            commit.trim(),
            parent_tip.as_str(),
        ],
        None,
    );
    Oid::parse(commit.trim()).unwrap()
}

#[test]
fn gitlink_manifest_returns_manifest_missing_without_rebuilding_sync_git() {
    let dir = TestDir::new();
    let root = dir.path();
    let checkout = init_sha1_checkout(root);
    let remote = init_remote(root, "origin", ObjectFormat::Sha1);
    let settings = detached_settings(&root.join("home"), &checkout, None);

    let init = init_board(Arc::clone(&settings), default_init_req(&remote, &checkout)).unwrap();
    let tip0 = init.tip.as_str();
    let events_oid = plumbing_in(&remote, &["rev-parse", &format!("{tip0}:events")], None);
    let missing_commit = "aa".repeat(20);
    let mut raw_tree = Vec::new();
    raw_tree.extend_from_slice(b"40000 events\0");
    raw_tree.extend_from_slice(&decode_hex(events_oid.trim()));
    raw_tree.extend_from_slice(b"160000 manifest.json\0");
    raw_tree.extend_from_slice(&decode_hex(&missing_commit));
    let gitlink_tree = plumbing_in(
        &remote,
        &["hash-object", "-t", "tree", "-w", "--stdin", "--literally"],
        Some(&raw_tree),
    );
    let gitlink_commit = plumbing_in(
        &remote,
        &[
            "commit-tree",
            gitlink_tree.trim(),
            "-p",
            tip0,
            "-m",
            "gitlink manifest",
        ],
        None,
    );
    plumbing_in(
        &remote,
        &["update-ref", DEFAULT_BOARD_REF, gitlink_commit.trim(), tip0],
        None,
    );

    let err = pull_board(&init.store, &mut NoopBoardValidator, Deadline::Never).unwrap_err();
    assert!(matches!(err, Error::ManifestMissing(_)), "{err}");
    let damaged: Vec<_> = std::fs::read_dir(init.store.dir())
        .unwrap()
        .flatten()
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with("sync.git.damaged-")
        })
        .collect();
    assert!(
        damaged.is_empty(),
        "gitlink manifest must not rebuild sync.git"
    );
}

#[test]
fn decoy_non_blob_manifest_rebuilds_and_large_or_duplicate_segments_are_safe() {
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
    let sync_git = init.store.sync_git_dir();
    unpack_objects(&sync_git);
    let decoy_tree = plumbing_in(&sync_git, &["mktree"], Some(b""));
    replace_loose_object(&sync_git, manifest_oid.trim(), decoy_tree.trim());
    let rebuilt = pull_board(&init.store, &mut NoopBoardValidator, Deadline::Never).unwrap();
    assert!(rebuilt.rebuilt.is_some());

    // Segment filename exceeding u32::MAX must be pulled and preserved across Exchange.
    let foreign = ReplicaId::parse("deadbeef").unwrap();
    let tip_big = plant_remote_replica_segments(
        &remote,
        &init.tip,
        foreign,
        &[("99999999999.jsonl", b"{\"v\":2,\"id\":\"big\"}\n")],
    );
    let pulled_big = pull_board(&init.store, &mut NoopBoardValidator, Deadline::Never).unwrap();
    assert_eq!(pulled_big.pulled, 1);
    let ex = exchange_board(&init.store, &mut NoopBoardValidator, None, Deadline::Never).unwrap();
    assert_eq!(ex.tip, tip_big);
    assert_eq!(ex.pushed, 0);

    // Duplicate segment entries in a raw replica tree must fail as RemoteDamaged before merge.
    let b1 = plumbing_in(
        &remote,
        &["hash-object", "-w", "--stdin"],
        Some(b"{\"v\":2,\"id\":\"d1\"}\n"),
    );
    let b2 = plumbing_in(
        &remote,
        &["hash-object", "-w", "--stdin"],
        Some(b"{\"v\":2,\"id\":\"d2\"}\n"),
    );
    let mut dup_rep = Vec::new();
    dup_rep.extend_from_slice(b"100644 000001.jsonl\0");
    dup_rep.extend_from_slice(&decode_hex(b1.trim()));
    dup_rep.extend_from_slice(b"100644 000001.jsonl\0");
    dup_rep.extend_from_slice(&decode_hex(b2.trim()));
    let dup_rep_tree = plumbing_in(
        &remote,
        &["hash-object", "-t", "tree", "-w", "--stdin", "--literally"],
        Some(&dup_rep),
    );
    let events_tree = plumbing_in(
        &remote,
        &["mktree"],
        Some(format!("040000 tree {}\t{foreign}\n", dup_rep_tree.trim()).as_bytes()),
    );
    let root_tree = plumbing_in(
        &remote,
        &["mktree"],
        Some(
            format!(
                "040000 tree {}\tevents\n100644 blob {}\tmanifest.json\n",
                events_tree.trim(),
                manifest_oid.trim()
            )
            .as_bytes(),
        ),
    );
    let dup_commit = plumbing_in(
        &remote,
        &[
            "commit-tree",
            root_tree.trim(),
            "-p",
            tip_big.as_str(),
            "-m",
            "dup seg",
        ],
        None,
    );
    plumbing_in(
        &remote,
        &[
            "update-ref",
            DEFAULT_BOARD_REF,
            dup_commit.trim(),
            tip_big.as_str(),
        ],
        None,
    );
    let dup_err = pull_board(&init.store, &mut NoopBoardValidator, Deadline::Never).unwrap_err();
    assert!(matches!(dup_err, Error::RemoteDamaged(_)), "{dup_err}");
}

#[test]
fn rotation_boundary_forks_are_detected_across_segments_for_foreign_and_own_replicas() {
    let dir = TestDir::new();
    let root = dir.path();
    let checkout = init_sha1_checkout(root);
    let remote = init_remote(root, "origin", ObjectFormat::Sha1);
    let settings = detached_settings(&root.join("home"), &checkout, None);

    let init = init_board(Arc::clone(&settings), default_init_req(&remote, &checkout)).unwrap();
    let foreign = ReplicaId::parse("cafebabe").unwrap();
    let foreign_dir = init.store.dir().join("events").join(foreign.as_str());
    std::fs::create_dir_all(&foreign_dir).unwrap();

    // Case A: local has 000001=A, 000002=B; remote has 000001=A+C (no 000002).
    std::fs::write(foreign_dir.join("000001.jsonl"), "{\"v\":2,\"id\":\"a\"}\n").unwrap();
    std::fs::write(foreign_dir.join("000002.jsonl"), "{\"v\":2,\"id\":\"b\"}\n").unwrap();
    let tip1 = plant_remote_replica_segments(
        &remote,
        &init.tip,
        foreign,
        &[(
            "000001.jsonl",
            b"{\"v\":2,\"id\":\"a\"}\n{\"v\":2,\"id\":\"c\"}\n",
        )],
    );
    let p1 = pull_board(&init.store, &mut NoopBoardValidator, Deadline::Never).unwrap();
    assert!(p1.forks.iter().any(|f| f.ends_with("000002.jsonl")));
    assert!(p1.forks.iter().any(|f| f.ends_with("000001.jsonl")));
    assert!(!foreign_dir.join("000002.jsonl").exists());

    // Case B: local has 000001=A+C+D; remote has 000001=A+C and 000002=E.
    std::fs::write(
        foreign_dir.join("000001.jsonl"),
        "{\"v\":2,\"id\":\"a\"}\n{\"v\":2,\"id\":\"c\"}\n{\"v\":2,\"id\":\"d\"}\n",
    )
    .unwrap();
    let tip2 = plant_remote_replica_segments(
        &remote,
        &tip1,
        foreign,
        &[
            (
                "000001.jsonl",
                b"{\"v\":2,\"id\":\"a\"}\n{\"v\":2,\"id\":\"c\"}\n",
            ),
            ("000002.jsonl", b"{\"v\":2,\"id\":\"e\"}\n"),
        ],
    );
    let p2 = pull_board(&init.store, &mut NoopBoardValidator, Deadline::Never).unwrap();
    assert!(p2.forks.iter().any(|f| f.ends_with("000001.jsonl")));
    assert_eq!(
        std::fs::read_to_string(foreign_dir.join("000002.jsonl")).unwrap(),
        "{\"v\":2,\"id\":\"e\"}\n"
    );

    // Case C: own replica local 000001=A, 000002=B vs remote 000001=A+C -> JournalFork.
    let own = init.binding.replica;
    let own_dir = init.store.dir().join("events").join(own.as_str());
    std::fs::create_dir_all(&own_dir).unwrap();
    std::fs::write(own_dir.join("000001.jsonl"), "{\"v\":2,\"id\":\"a\"}\n").unwrap();
    std::fs::write(own_dir.join("000002.jsonl"), "{\"v\":2,\"id\":\"b\"}\n").unwrap();
    plant_remote_replica_segments(
        &remote,
        &tip2,
        own,
        &[(
            "000001.jsonl",
            b"{\"v\":2,\"id\":\"a\"}\n{\"v\":2,\"id\":\"c\"}\n",
        )],
    );
    let own_err = pull_board(&init.store, &mut NoopBoardValidator, Deadline::Never).unwrap_err();
    assert!(matches!(own_err, Error::JournalFork(_)), "{own_err}");
}

#[test]
fn same_endpoint_reattach_backup_rollback_reassigned_alias_and_invalid_lease_are_safe() {
    let dir = TestDir::new();
    let root = dir.path();
    let checkout = init_sha1_checkout(root);
    let remote = init_remote(root, "origin", ObjectFormat::Sha1);
    let remote_b = init_remote(root, "board-b", ObjectFormat::Sha1);
    let mirror = init_remote(root, "mirror", ObjectFormat::Sha1);
    let home = root.join("home");
    let settings = detached_settings(&home, &checkout, None);

    // Corrupt registry.json fails auto-alias init BEFORE creating remote ref.
    let bad_home = root.join("bad-home");
    let bad_settings = detached_settings(&bad_home, &checkout, None);
    let boards_dir = boards_root(&bad_settings).unwrap();
    std::fs::create_dir_all(&boards_dir).unwrap();
    std::fs::write(boards_dir.join("registry.json"), b"{corrupt").unwrap();
    let mut auto_req = default_init_req(&remote, &checkout);
    auto_req.alias = None;
    assert!(init_board(Arc::clone(&bad_settings), auto_req).is_err());
    assert_eq!(remote_tip(&remote, DEFAULT_BOARD_REF), None);

    let init = init_board(Arc::clone(&settings), default_init_req(&remote, &checkout)).unwrap();
    let pre_s_tip = init.tip.clone();
    append_line(&init.store, r#"{"v":2,"id":"only-copy"}"#);
    exchange_board(&init.store, &mut NoopBoardValidator, None, Deadline::Never).unwrap();
    leave_alias(&settings, "company", Deadline::Never, None).unwrap();

    // Roll remote back before S, then rejoin SAME endpoint with failed post-attach refresh.
    plumbing_in(
        &remote,
        &["update-ref", DEFAULT_BOARD_REF, pre_s_tip.as_str()],
        None,
    );
    let fp_fail2 = detached_settings(
        &home,
        &checkout,
        Some("fetch.result@nth(2)=error(REMOTE_UNREACHABLE)"),
    );
    let reattached =
        join_board(Arc::clone(&fp_fail2), default_join_req(&remote, &checkout)).unwrap();
    assert!(reattached.reattached);
    assert!(!reattached.warnings.is_empty());
    // Safe forget MUST refuse because refreshed published_state reflects the rolled-back remote!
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

    // Invalid uncertain-push lease (missing fetched_tip or wrong OID format) stays Stale.
    let sha256_fake = Oid::parse(&"ab".repeat(32)).unwrap();
    let ws_lock = reattached.store.lock_ws(Deadline::Never, None).unwrap();
    ws_lock
        .write_uncertain_push(&UncertainPush {
            binding_epoch: reattached.binding.binding_epoch,
            endpoint: reattached.binding.endpoint.clone(),
            fetched_tip: Some(sha256_fake),
            commit_oid: Oid::parse(&"11".repeat(20)).unwrap(),
            commit_published: PublishedState::empty_for(&reattached.binding),
        })
        .unwrap();
    drop(ws_lock);
    let mut pulled =
        pull_board(&reattached.store, &mut NoopBoardValidator, Deadline::Never).unwrap();
    assert_eq!(pulled.uncertain, UncertainResolution::StaleLeftUntouched);
    assert!(
        UncertainPush::read(reattached.store.dir())
            .unwrap()
            .is_some()
    );
    // Mutating BoardPullOutcome.tip must not forge SeededTip.
    let orig_seed = pulled.seeded_tip();
    pulled.tip = Oid::parse(&"99".repeat(20)).unwrap();
    assert_eq!(pulled.seeded_tip(), orig_seed);

    assert_rebind_refuses_reassigned_alias(
        &settings, &home, root, &checkout, &remote, &remote_b, mirror,
    );
}

fn assert_rebind_refuses_reassigned_alias(
    settings: &Arc<Settings>,
    home: &Path,
    root: &Path,
    checkout: &Path,
    remote: &Path,
    remote_b: &Path,
    mirror: std::path::PathBuf,
) {
    plumbing_in(
        remote,
        &[
            "push",
            mirror.to_str().unwrap(),
            &format!("{DEFAULT_BOARD_REF}:{DEFAULT_BOARD_REF}"),
        ],
        None,
    );
    let other_settings = detached_settings(&root.join("other-home"), checkout, None);
    init_board(other_settings, default_init_req(remote_b, checkout)).unwrap();

    let gate = Gate::from_path(root.join("reassign-gate"));
    let settings_gate = detached_settings(home, checkout, Some(&gate.at("fetch.fetched")));
    let done = Arc::new(AtomicBool::new(false));
    let done_bg = Arc::clone(&done);
    let checkout_bg = checkout.to_path_buf();
    let handle = std::thread::spawn(move || {
        let res = rebind_board(
            settings_gate,
            BoardRebindRequest {
                alias: "company".to_owned(),
                new_remote: mirror.to_str().unwrap().to_owned(),
                caller_cwd: checkout_bg,
                ssh_command: SshCommandUpdate::Keep,
                force: ForceMode::Force,
                lock_deadline: Deadline::Never,
            },
        );
        done_bg.store(true, Ordering::SeqCst);
        res
    });
    let board_b_dir = gate
        .meet(&|| done.load(Ordering::SeqCst), || {
            leave_alias(settings, "company", Deadline::Never, None).unwrap();
            let b_joined =
                join_board(Arc::clone(settings), default_join_req(remote_b, checkout)).unwrap();
            b_joined.store.dir().to_path_buf()
        })
        .expect("rebind missed gate");
    let err = handle.join().unwrap().unwrap_err();
    assert!(matches!(
        err,
        Error::Store(beadroll_store::Error::NotJoined(_))
    ));
    assert_eq!(
        BoardBinding::read(&board_b_dir)
            .unwrap()
            .unwrap()
            .binding_epoch,
        1
    );
}
