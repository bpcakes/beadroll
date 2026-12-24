use std::sync::Arc;

use beadroll_core::board::DEFAULT_BOARD_REF;
use beadroll_git::{Deadline, ObjectFormat, Oid};
use beadroll_store::{BoardBinding, BoardMeta, BoardStore, ForceMode, UncertainPush, leave_alias};
use beadroll_test_support::{Gate, executable, git_command, plumbing_in};

use super::tests_support::{
    TestDir, append_line, default_init_req, default_join_req, detached_settings, init_remote,
    init_sha1_checkout, remote_tip, write_synthetic_uncertain,
};
use super::*;
use crate::error::Error;
use crate::link::{MergeProgress, SyncDirection};

struct FailExchangeValidator;

impl BoardValidator for FailExchangeValidator {
    type State = ();

    fn validate_after_merge(
        &mut self,
        _ws_lock: &beadroll_store::BoardWsLock<'_>,
        direction: SyncDirection,
        _progress: MergeProgress,
    ) -> Result<(), Error> {
        if direction == SyncDirection::Exchange {
            return Err(Error::JournalFork("validator rejected".to_owned()));
        }
        Ok(())
    }
}

#[test]
fn exchange_refuses_a_push_marker_of_another_binding_and_leaves_it_in_place() {
    let dir = TestDir::new();
    let (init_a, _join_b, setup_a) = dir.init_board_pair();
    let tip = remote_tip(&setup_a.remote, DEFAULT_BOARD_REF).unwrap();
    let another = BoardBinding {
        binding_epoch: init_a.binding.binding_epoch + 1,
        ..init_a.binding.clone()
    };
    let fake_commit = Oid::parse(&"22".repeat(20)).unwrap();
    write_synthetic_uncertain(&init_a.store, &another, tip.clone(), fake_commit);
    let marker = UncertainPush::read(init_a.store.dir()).unwrap();
    append_line(&init_a.store, r#"{"v":2,"id":"a1"}"#);

    let refused = exchange_board(
        &init_a.store,
        &mut NoopBoardValidator,
        None,
        Deadline::Never,
    )
    .unwrap_err();
    assert!(
        (refused.error.to_string()).contains("bead board rebind --force"),
        "{refused:?}"
    );
    assert_eq!(refused.publication, BoardPublication::Unconfirmed);
    assert_eq!(UncertainPush::read(init_a.store.dir()).unwrap(), marker);
    assert_eq!(remote_tip(&setup_a.remote, DEFAULT_BOARD_REF), Some(tip));
}

#[test]
fn a_push_marker_that_was_not_flushed_stops_the_push_and_is_settled_by_the_next_exchange() {
    let dir = TestDir::new();
    let (init_a, _join_b, setup_a) = dir.init_board_pair();
    let tip = remote_tip(&setup_a.remote, DEFAULT_BOARD_REF).unwrap();
    append_line(&init_a.store, r#"{"v":2,"id":"a1"}"#);
    let failing = detached_settings(
        &setup_a.home,
        &setup_a.checkout,
        Some("dir-flush:uncertain-push.json=errno(EIO)"),
    );
    let failing = BoardStore::open_alias(failing, "company").unwrap();

    let stopped =
        exchange_board(&failing, &mut NoopBoardValidator, None, Deadline::Never).unwrap_err();
    assert!(
        matches!(stopped.error, Error::Store(beadroll_store::Error::Io(_))),
        "{stopped:?}"
    );
    assert_eq!(stopped.publication, BoardPublication::Unconfirmed);
    let marker = UncertainPush::read(init_a.store.dir()).unwrap().unwrap();
    assert_eq!(marker.fetched_tip.as_ref(), Some(&tip));
    let remote = remote_tip(&setup_a.remote, DEFAULT_BOARD_REF);
    assert_eq!(remote.as_ref(), Some(&tip));

    let settled = exchange_board(
        &init_a.store,
        &mut NoopBoardValidator,
        None,
        Deadline::Never,
    )
    .unwrap();
    assert_eq!(settled.publication, BoardPublication::Confirmed);
    let remote = remote_tip(&setup_a.remote, DEFAULT_BOARD_REF);
    assert_eq!(remote, Some(settled.tip));
    assert_ne!(remote, Some(tip));
    assert_eq!(UncertainPush::read(init_a.store.dir()).unwrap(), None);
}

#[test]
fn stale_seed_preserves_uncertain_push_and_seeded_noop_detects_deleted_ref() {
    let dir = TestDir::new();
    let (init_a, join_b, setup_a) = dir.init_board_pair();
    let remote = setup_a.remote;
    let seed0 = pull_board(&init_a.store, &mut NoopBoardValidator, Deadline::Never)
        .unwrap()
        .seeded_tip();

    append_line(&join_b.store, r#"{"v":2,"id":"b1"}"#);
    let b_out = exchange_board(
        &join_b.store,
        &mut NoopBoardValidator,
        None,
        Deadline::Never,
    )
    .unwrap();

    let fake_commit = Oid::parse(&"22".repeat(20)).unwrap();
    write_synthetic_uncertain(&init_a.store, &init_a.binding, b_out.tip, fake_commit);

    let failed = exchange_board(
        &init_a.store,
        &mut FailExchangeValidator,
        Some(seed0),
        Deadline::Never,
    )
    .unwrap_err();
    assert_eq!(failed.pulled, 1);
    assert_eq!(failed.progress, MergeProgress::Merged);
    assert!(UncertainPush::read(init_a.store.dir()).unwrap().is_some());

    let ws_lock = init_a.store.lock_ws(Deadline::Never, None).unwrap();
    ws_lock.clear_uncertain_push().unwrap();
    drop(ws_lock);
    let seed1 = pull_board(&init_a.store, &mut NoopBoardValidator, Deadline::Never)
        .unwrap()
        .seeded_tip();
    plumbing_in(&remote, &["update-ref", "-d", DEFAULT_BOARD_REF], None);
    let noop_err = exchange_board(
        &init_a.store,
        &mut NoopBoardValidator,
        Some(seed1),
        Deadline::Never,
    )
    .unwrap_err();
    assert!(
        matches!(noop_err.error, Error::ManifestMissing(_)),
        "{:?}",
        noop_err.error
    );
}

#[test]
fn rejected_retry_succeeds_across_two_stores_and_preserves_prior_inflight() {
    let dir = TestDir::new();
    let root = dir.path();
    let (init_a, join_b, setup_a) = dir.init_board_pair();
    let remote = setup_a.remote;
    let home_a = setup_a.home;
    let checkout = setup_a.checkout;

    append_line(&init_a.store, r#"{"v":2,"id":"a-race"}"#);
    let gate = Gate::from_path(root.join("race-gate"));
    let fp = format!("{};backoff@always=skip", gate.at("push.before"));
    let settings_a_gate = detached_settings(&home_a, &checkout, Some(&fp));
    let store_a = BoardStore::open_alias(Arc::clone(&settings_a_gate), "company").unwrap();
    let (result, met) = gate.run_and_meet(
        move || exchange_board(&store_a, &mut NoopBoardValidator, None, Deadline::Never),
        || {
            append_line(&join_b.store, r#"{"v":2,"id":"b-wins-first"}"#);
            exchange_board(
                &join_b.store,
                &mut NoopBoardValidator,
                None,
                Deadline::Never,
            )
            .unwrap();
        },
    );
    met.expect("push thread missed push.before gate");
    let ex = result.unwrap();
    assert_eq!(ex.publication, BoardPublication::Confirmed);
    assert_eq!(ex.attempts, 2);
    assert_eq!(ex.pulled, 1);
    assert_eq!(ex.pushed, 1);

    let tip_now = remote_tip(&remote, DEFAULT_BOARD_REF).unwrap();
    let fake_commit = Oid::parse(&"33".repeat(20)).unwrap();
    write_synthetic_uncertain(&init_a.store, &init_a.binding, tip_now, fake_commit.clone());
    append_line(&init_a.store, r#"{"v":2,"id":"a-blocked"}"#);

    let ref_lock = remote.join(format!("{DEFAULT_BOARD_REF}.lock"));
    std::fs::write(&ref_lock, b"held").unwrap();
    let fast_settings = detached_settings(&home_a, &checkout, Some("backoff@always=skip"));
    let fast_store = BoardStore::open_alias(Arc::clone(&fast_settings), "company").unwrap();
    let exhausted =
        exchange_board(&fast_store, &mut NoopBoardValidator, None, Deadline::Never).unwrap_err();
    assert!(
        matches!(exhausted.error, Error::SyncConflict(_)),
        "{:?}",
        exhausted.error
    );
    assert_eq!(
        UncertainPush::read(init_a.store.dir())
            .unwrap()
            .unwrap()
            .commit_oid,
        fake_commit
    );
    std::fs::remove_file(&ref_lock).unwrap();

    let hook_path = remote.join("hooks").join("pre-receive");
    std::fs::create_dir_all(hook_path.parent().unwrap()).unwrap();
    executable(&hook_path, "#!/bin/sh\nexit 1\n");
    let refused =
        exchange_board(&fast_store, &mut NoopBoardValidator, None, Deadline::Never).unwrap_err();
    assert!(
        matches!(refused.error, Error::RemoteRefused(_)),
        "{:?}",
        refused.error
    );
    assert_eq!(
        UncertainPush::read(init_a.store.dir())
            .unwrap()
            .unwrap()
            .commit_oid,
        fake_commit
    );
}

fn plant_foreign_fork_commit(
    remote: &std::path::Path,
    parent_tip: &Oid,
    b_rep: beadroll_core::id::ReplicaId,
) {
    let manifest_oid = plumbing_in(
        remote,
        &["rev-parse", &format!("{parent_tip}:manifest.json")],
        None,
    );
    let forked_blob = plumbing_in(
        remote,
        &["hash-object", "-w", "--stdin"],
        Some(b"{\"v\":2,\"id\":\"fork-1\"}\n"),
    );
    let b_tree = plumbing_in(
        remote,
        &["mktree"],
        Some(format!("100644 blob {}\t000001.jsonl\n", forked_blob.trim()).as_bytes()),
    );
    let events_tree = plumbing_in(
        remote,
        &["mktree"],
        Some(format!("040000 tree {}\t{b_rep}\n", b_tree.trim()).as_bytes()),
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
    let forked_commit = plumbing_in(
        remote,
        &[
            "commit-tree",
            root_tree.trim(),
            "-p",
            parent_tip.as_str(),
            "-m",
            "foreign fork",
        ],
        None,
    );
    plumbing_in(
        remote,
        &[
            "update-ref",
            DEFAULT_BOARD_REF,
            forked_commit.trim(),
            parent_tip.as_str(),
        ],
        None,
    );
}

#[test]
fn foreign_fork_archives_higher_rotated_segments_and_prevents_republish() {
    let dir = TestDir::new();
    let (init_a, join_b, setup_a) = dir.init_board_pair();
    let remote = setup_a.remote;

    let b_rep = join_b.binding.replica;
    let b_dir = join_b.store.dir().join("events").join(b_rep.as_str());
    std::fs::create_dir_all(&b_dir).unwrap();
    std::fs::write(b_dir.join("000001.jsonl"), "{\"v\":2,\"id\":\"old-1\"}\n").unwrap();
    std::fs::write(b_dir.join("000002.jsonl"), "{\"v\":2,\"id\":\"old-2\"}\n").unwrap();
    let pushed = exchange_board(
        &join_b.store,
        &mut NoopBoardValidator,
        None,
        Deadline::Never,
    )
    .unwrap();
    pull_board(&init_a.store, &mut NoopBoardValidator, Deadline::Never).unwrap();
    let a_b_seg2 = init_a
        .store
        .dir()
        .join("events")
        .join(b_rep.as_str())
        .join("000002.jsonl");
    assert!(a_b_seg2.exists());

    plant_foreign_fork_commit(&remote, &pushed.tip, b_rep);

    let failed = exchange_board(
        &init_a.store,
        &mut FailExchangeValidator,
        None,
        Deadline::Never,
    )
    .unwrap_err();
    assert_eq!(failed.progress, MergeProgress::Merged);
    assert!(
        failed.forks.iter().any(|p| p.ends_with("000002.jsonl")),
        "{:?}",
        failed.forks
    );
    assert!(
        failed.forks.iter().any(|p| p.ends_with("000001.jsonl")),
        "{:?}",
        failed.forks
    );
    assert!(!a_b_seg2.exists());

    let clean = exchange_board(
        &init_a.store,
        &mut NoopBoardValidator,
        None,
        Deadline::Never,
    )
    .unwrap();
    assert_eq!(clean.pushed, 0);
    let has_seg2 = git_command()
        .arg("--git-dir")
        .arg(&remote)
        .args([
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("{}:events/{b_rep}/000002.jsonl", clean.tip),
        ])
        .status()
        .unwrap()
        .success();
    assert!(!has_seg2);
}

#[test]
fn rebind_racing_leave_alias_and_reattach_refresh_failure_preserve_state() {
    let dir = TestDir::new();
    let root = dir.path();
    let checkout = init_sha1_checkout(root);
    let remote = init_remote(root, "origin", ObjectFormat::Sha1);
    let mirror = init_remote(root, "mirror", ObjectFormat::Sha1);
    let home = root.join("home");
    let settings = detached_settings(&home, &checkout, None);

    let init = init_board(Arc::clone(&settings), default_init_req(&remote, &checkout)).unwrap();
    plumbing_in(
        &remote,
        &[
            "push",
            mirror.to_str().unwrap(),
            &format!("{DEFAULT_BOARD_REF}:{DEFAULT_BOARD_REF}"),
        ],
        None,
    );

    let gate = Gate::from_path(root.join("leave-race"));
    let settings_gate = detached_settings(&home, &checkout, Some(&gate.at("fetch.fetched")));
    let request = BoardRebindRequest {
        alias: "company".to_owned(),
        new_remote: mirror.to_str().unwrap().to_owned(),
        caller_cwd: checkout.clone(),
        ssh_command: SshCommandUpdate::Keep,
        force: ForceMode::Safe,
        lock_deadline: Deadline::Never,
    };
    let (result, met) = gate.run_and_meet(
        || rebind_board(settings_gate, request),
        || {
            leave_alias(&settings, "company", Deadline::Never, None).unwrap();
        },
    );
    met.expect("rebind missed gate");
    let raced_err = result.unwrap_err();
    assert!(matches!(
        raced_err,
        Error::Store(beadroll_store::Error::NotJoined(_))
    ));
    assert_eq!(
        BoardBinding::read(init.store.dir())
            .unwrap()
            .unwrap()
            .binding_epoch,
        1
    );

    let fp_reattach = detached_settings(
        &home,
        &checkout,
        Some("fetch.result@nth(2)=error(REMOTE_UNREACHABLE)"),
    );
    let reattached = join_board(
        Arc::clone(&fp_reattach),
        default_join_req(&mirror, &checkout),
    )
    .unwrap();
    assert!(reattached.reattached);
    assert!(!reattached.warnings.is_empty());
    let meta = BoardMeta::read(reattached.store.dir()).unwrap();
    assert!(
        meta.published_state
            .unwrap()
            .matches_binding(&reattached.binding)
    );
}
