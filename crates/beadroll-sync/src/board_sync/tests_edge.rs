use std::path::Path;
use std::sync::Arc;

use beadroll_core::board::DEFAULT_BOARD_REF;
use beadroll_core::id::ReplicaId;
use beadroll_git::{Deadline, ObjectFormat, Oid};
use beadroll_store::{
    BoardBinding, BoardStore, ForceMode, ForgetTarget, PublishedState, UncertainPush, forget_board,
};
use beadroll_test_support::{plumbing_in, replace_loose_object, unpack_objects};

use super::tests_support::{
    TestDir, append_line, default_init_req, default_join_req, detached_settings, init_remote,
    init_sha1_checkout,
};
use super::*;
use crate::error::Error;

fn write_synthetic_uncertain(
    store: &BoardStore,
    binding: &BoardBinding,
    fetched_tip: Oid,
    commit_oid: Oid,
) {
    let ws_lock = store.lock_ws(Deadline::Never, None).unwrap();
    ws_lock
        .write_uncertain_push(&UncertainPush {
            binding_epoch: binding.binding_epoch,
            endpoint: binding.endpoint.clone(),
            fetched_tip: Some(fetched_tip),
            commit_oid,
            commit_published: PublishedState::empty_for(binding),
        })
        .unwrap();
}

fn install_format_text_refusal_hook(repo: &Path) {
    let hook = repo.join("hooks").join("pre-receive");
    std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
    std::fs::write(
        &hook,
        "#!/bin/sh\necho 'error: unsupported object format' >&2\nexit 1\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
}

#[test]
fn rollback_then_refused_exchange_blocks_safe_forget_and_relayed_hook_text_is_not_format_mismatch()
{
    let dir = TestDir::new();
    let root = dir.path();
    let checkout = init_sha1_checkout(root);
    let remote = init_remote(root, "origin", ObjectFormat::Sha1);
    let remote_hooked = init_remote(root, "hooked", ObjectFormat::Sha1);
    let settings = detached_settings(&root.join("home"), &checkout, None);

    install_format_text_refusal_hook(&remote_hooked);
    let init_err = init_board(
        Arc::clone(&settings),
        default_init_req(&remote_hooked, &checkout),
    )
    .unwrap_err();
    assert!(
        matches!(init_err, Error::RemoteRefused(_)),
        "relayed hook text must remain RemoteRefused, got: {init_err}"
    );

    let init = init_board(Arc::clone(&settings), default_init_req(&remote, &checkout)).unwrap();
    let pre_s = init.tip.clone();
    append_line(&init.store, r#"{"v":2,"id":"only-copy"}"#);
    exchange_board(&init.store, &mut NoopBoardValidator, None, Deadline::Never).unwrap();

    plumbing_in(
        &remote,
        &["update-ref", DEFAULT_BOARD_REF, pre_s.as_str()],
        None,
    );
    install_format_text_refusal_hook(&remote);
    let refused =
        exchange_board(&init.store, &mut NoopBoardValidator, None, Deadline::Never).unwrap_err();
    assert!(matches!(refused.error, Error::RemoteRefused(_)));
    assert_eq!(UncertainPush::read(init.store.dir()).unwrap(), None);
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
fn null_lease_stays_stale_and_decoy_root_with_valid_non_blob_manifest_rebuilds() {
    let dir = TestDir::new();
    let root = dir.path();
    let checkout = init_sha1_checkout(root);
    let remote = init_remote(root, "origin", ObjectFormat::Sha1);
    let settings = detached_settings(&root.join("home"), &checkout, None);

    let init = init_board(Arc::clone(&settings), default_init_req(&remote, &checkout)).unwrap();
    let null_oid = Oid::parse(&"00".repeat(20)).unwrap();
    write_synthetic_uncertain(
        &init.store,
        &init.binding,
        null_oid,
        Oid::parse(&"11".repeat(20)).unwrap(),
    );
    let p_null = pull_board(&init.store, &mut NoopBoardValidator, Deadline::Never).unwrap();
    assert_eq!(p_null.uncertain, UncertainResolution::StaleLeftUntouched);
    init.store
        .lock_ws(Deadline::Never, None)
        .unwrap()
        .clear_uncertain_push()
        .unwrap();

    let sync_git = init.store.sync_git_dir();
    unpack_objects(&sync_git);
    let root_tree = plumbing_in(
        &remote,
        &["rev-parse", &format!("{}^{{tree}}", init.tip)],
        None,
    );
    let empty_tree = plumbing_in(&sync_git, &["mktree"], Some(b""));
    let decoy_root = plumbing_in(
        &sync_git,
        &["mktree"],
        Some(
            format!(
                "040000 tree {}\tevents\n040000 tree {}\tmanifest.json\n",
                empty_tree.trim(),
                empty_tree.trim()
            )
            .as_bytes(),
        ),
    );
    replace_loose_object(&sync_git, root_tree.trim(), decoy_root.trim());
    let p_decoy = pull_board(&init.store, &mut NoopBoardValidator, Deadline::Never).unwrap();
    assert!(p_decoy.rebuilt.is_some());
}

fn commit_replica_tree(
    remote: &Path,
    parent: &str,
    manifest_oid: &str,
    rep: ReplicaId,
    rep_tree: &str,
    msg: &str,
) -> String {
    let et = plumbing_in(
        remote,
        &["mktree"],
        Some(format!("040000 tree {rep_tree}\t{rep}\n").as_bytes()),
    );
    let rt = plumbing_in(
        remote,
        &["mktree"],
        Some(
            format!(
                "040000 tree {}\tevents\n100644 blob {manifest_oid}\tmanifest.json\n",
                et.trim()
            )
            .as_bytes(),
        ),
    );
    let commit = plumbing_in(
        remote,
        &["commit-tree", rt.trim(), "-p", parent, "-m", msg],
        None,
    );
    plumbing_in(
        remote,
        &["update-ref", DEFAULT_BOARD_REF, commit.trim(), parent],
        None,
    );
    commit.trim().to_owned()
}

#[test]
fn disjoint_rotated_filenames_and_directory_at_segment_path_are_handled() {
    let dir = TestDir::new();
    let root = dir.path();
    let checkout = init_sha1_checkout(root);
    let remote = init_remote(root, "origin", ObjectFormat::Sha1);
    let settings = detached_settings(&root.join("home"), &checkout, None);

    let init = init_board(Arc::clone(&settings), default_init_req(&remote, &checkout)).unwrap();
    let foreign = ReplicaId::parse("feedface").unwrap();
    let fdir = init.store.dir().join("events").join(foreign.as_str());
    std::fs::create_dir_all(&fdir).unwrap();
    std::fs::write(fdir.join("000001.jsonl"), "{\"v\":2,\"id\":\"a\"}\n").unwrap();
    std::fs::write(fdir.join("000002.jsonl"), "{\"v\":2,\"id\":\"b\"}\n").unwrap();
    let manifest_oid = plumbing_in(
        &remote,
        &["rev-parse", &format!("{}:manifest.json", init.tip)],
        None,
    );
    let ba = plumbing_in(
        &remote,
        &["hash-object", "-w", "--stdin"],
        Some(b"{\"v\":2,\"id\":\"a\"}\n"),
    );
    let bc = plumbing_in(
        &remote,
        &["hash-object", "-w", "--stdin"],
        Some(b"{\"v\":2,\"id\":\"c\"}\n"),
    );
    let ft = plumbing_in(
        &remote,
        &["mktree"],
        Some(
            format!(
                "100644 blob {}\t000001.jsonl\n100644 blob {}\t000003.jsonl\n",
                ba.trim(),
                bc.trim()
            )
            .as_bytes(),
        ),
    );
    let c1 = commit_replica_tree(
        &remote,
        init.tip.as_str(),
        manifest_oid.trim(),
        foreign,
        ft.trim(),
        "disjoint",
    );
    let p_disj = pull_board(&init.store, &mut NoopBoardValidator, Deadline::Never).unwrap();
    assert!(p_disj.forks.iter().any(|f| f.ends_with("000002.jsonl")));
    assert!(!fdir.join("000002.jsonl").exists());
    assert!(fdir.join("000003.jsonl").exists());

    let sub = plumbing_in(
        &remote,
        &["mktree"],
        Some(format!("100644 blob {}\tpart\n", ba.trim()).as_bytes()),
    );
    let dt = plumbing_in(
        &remote,
        &["mktree"],
        Some(format!("040000 tree {}\t000001.jsonl\n", sub.trim()).as_bytes()),
    );
    commit_replica_tree(
        &remote,
        &c1,
        manifest_oid.trim(),
        foreign,
        dt.trim(),
        "dir seg",
    );
    let dir_err = pull_board(&init.store, &mut NoopBoardValidator, Deadline::Never).unwrap_err();
    assert!(matches!(dir_err, Error::RemoteDamaged(_)), "{dir_err}");
}

fn commit_divergent_own_segment(remote: &Path, base_tip: &Oid, rep: ReplicaId, line: &[u8]) {
    let manifest_oid = plumbing_in(
        remote,
        &["rev-parse", &format!("{base_tip}:manifest.json")],
        None,
    );
    let blob = plumbing_in(remote, &["hash-object", "-w", "--stdin"], Some(line));
    let rt = plumbing_in(
        remote,
        &["mktree"],
        Some(format!("100644 blob {}\t000001.jsonl\n", blob.trim()).as_bytes()),
    );
    commit_replica_tree(
        remote,
        base_tip.as_str(),
        manifest_oid.trim(),
        rep,
        rt.trim(),
        "divergent own",
    );
}

#[test]
fn own_fork_after_rollback_blocks_safe_forget_in_pull_and_exchange() {
    let dir = TestDir::new();
    let root = dir.path();
    let checkout = init_sha1_checkout(root);
    let remote = init_remote(root, "origin", ObjectFormat::Sha1);
    let home_a = root.join("home-a");
    let home_b = root.join("home-b");
    let settings_a = detached_settings(&home_a, &checkout, None);
    let settings_b = detached_settings(&home_b, &checkout, None);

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
    let pre_a = init.tip.clone();
    append_line(&init.store, r#"{"v":2,"id":"a-only-copy"}"#);
    exchange_board(&init.store, &mut NoopBoardValidator, None, Deadline::Never).unwrap();
    append_line(&join_b.store, r#"{"v":2,"id":"b-only-copy"}"#);
    exchange_board(
        &join_b.store,
        &mut NoopBoardValidator,
        None,
        Deadline::Never,
    )
    .unwrap();

    // Roll remote back and publish a divergent segment under A's own replica: pull_board hits
    // JournalFork, yet must already have invalidated A's stale published_state digest.
    plumbing_in(
        &remote,
        &["update-ref", DEFAULT_BOARD_REF, pre_a.as_str()],
        None,
    );
    commit_divergent_own_segment(
        &remote,
        &pre_a,
        init.binding.replica,
        b"{\"v\":2,\"id\":\"a-div\"}\n",
    );
    let pull_err = pull_board(&init.store, &mut NoopBoardValidator, Deadline::Never).unwrap_err();
    assert!(matches!(pull_err, Error::JournalFork(_)), "{pull_err}");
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

    // Same for exchange_board on B's own-replica fork after rollback.
    plumbing_in(
        &remote,
        &["update-ref", DEFAULT_BOARD_REF, pre_a.as_str()],
        None,
    );
    commit_divergent_own_segment(
        &remote,
        &pre_a,
        join_b.binding.replica,
        b"{\"v\":2,\"id\":\"b-div\"}\n",
    );
    let ex_err = exchange_board(
        &join_b.store,
        &mut NoopBoardValidator,
        None,
        Deadline::Never,
    )
    .unwrap_err();
    assert!(
        matches!(ex_err.error, Error::JournalFork(_)),
        "{}",
        ex_err.error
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
fn noncanonical_events_leaves_and_missing_lower_segment_are_remote_damaged() {
    let dir = TestDir::new();
    let root = dir.path();
    let checkout = init_sha1_checkout(root);
    let remote = init_remote(root, "origin", ObjectFormat::Sha1);
    let settings = detached_settings(&root.join("home"), &checkout, None);

    let init = init_board(Arc::clone(&settings), default_init_req(&remote, &checkout)).unwrap();
    let pre_a = init.tip.clone();
    let manifest_oid = plumbing_in(
        &remote,
        &["rev-parse", &format!("{pre_a}:manifest.json")],
        None,
    );
    let blob = plumbing_in(
        &remote,
        &["hash-object", "-w", "--stdin"],
        Some(b"{\"v\":2,\"id\":\"x\"}\n"),
    );
    let foreign = ReplicaId::parse("deadbeef").unwrap();
    let bad_leaf = plumbing_in(
        &remote,
        &["mktree"],
        Some(format!("100644 blob {}\trecovered.jsonl\n", blob.trim()).as_bytes()),
    );
    let c_leaf = commit_replica_tree(
        &remote,
        pre_a.as_str(),
        manifest_oid.trim(),
        foreign,
        bad_leaf.trim(),
        "noncanonical leaf",
    );
    let leaf_err = pull_board(&init.store, &mut NoopBoardValidator, Deadline::Never).unwrap_err();
    assert!(matches!(leaf_err, Error::RemoteDamaged(_)), "{leaf_err}");

    let bad_events = plumbing_in(
        &remote,
        &["mktree"],
        Some(format!("100644 blob {}\tdeadbeef\n", blob.trim()).as_bytes()),
    );
    let bad_root = plumbing_in(
        &remote,
        &["mktree"],
        Some(
            format!(
                "040000 tree {}\tevents\n100644 blob {}\tmanifest.json\n",
                bad_events.trim(),
                manifest_oid.trim()
            )
            .as_bytes(),
        ),
    );
    let c_blob_rep = plumbing_in(
        &remote,
        &[
            "commit-tree",
            bad_root.trim(),
            "-p",
            &c_leaf,
            "-m",
            "blob at replica",
        ],
        None,
    );
    plumbing_in(
        &remote,
        &["update-ref", DEFAULT_BOARD_REF, c_blob_rep.trim()],
        None,
    );
    let blob_rep_err =
        pull_board(&init.store, &mut NoopBoardValidator, Deadline::Never).unwrap_err();
    assert!(
        matches!(blob_rep_err, Error::RemoteDamaged(_)),
        "{blob_rep_err}"
    );

    // Remote missing lower segment 000001.jsonl while containing 000002.jsonl must return
    // RemoteDamaged and leave local 000001.jsonl intact.
    let fdir = init.store.dir().join("events").join(foreign.as_str());
    std::fs::create_dir_all(&fdir).unwrap();
    std::fs::write(fdir.join("000001.jsonl"), "{\"v\":2,\"id\":\"x\"}\n").unwrap();
    std::fs::write(fdir.join("000002.jsonl"), "{\"v\":2,\"id\":\"x\"}\n").unwrap();
    let missing_lower = plumbing_in(
        &remote,
        &["mktree"],
        Some(format!("100644 blob {}\t000002.jsonl\n", blob.trim()).as_bytes()),
    );
    commit_replica_tree(
        &remote,
        c_blob_rep.trim(),
        manifest_oid.trim(),
        foreign,
        missing_lower.trim(),
        "missing lower",
    );
    let hole_err = pull_board(&init.store, &mut NoopBoardValidator, Deadline::Never).unwrap_err();
    assert!(matches!(hole_err, Error::RemoteDamaged(_)), "{hole_err}");
    assert!(fdir.join("000001.jsonl").exists());
}
