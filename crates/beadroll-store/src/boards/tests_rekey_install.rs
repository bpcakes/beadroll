use std::os::unix::fs::PermissionsExt as _;

use beadroll_core::board::{DEFAULT_BOARD_REF, OldSegmentTruncate, SegmentData};
use beadroll_core::id::ReplicaId;
use beadroll_git::{Deadline, ObjectFormat};

use super::tests::{install_board, test_settings};
use super::*;
use crate::error::Error;
use crate::layout;

#[test]
fn overlapping_truncate_and_install_refuses_tampered_retained_prefix_before_commit() {
    let tmp = tempfile::tempdir().unwrap();
    let settings = test_settings(tmp.path());
    let (binding, store) = install_board(
        &settings,
        "board-0195a3f1abcd",
        DEFAULT_BOARD_REF,
        ObjectFormat::Sha1,
        &BoardMeta::default(),
        "team",
        SetDefault::MakeDefaultIfFirst,
    );
    let old_replica = binding.replica;
    let new_replica = ReplicaId::parse("11223344").unwrap();
    let old_dir = store.dir().join(layout::EVENTS).join(old_replica.as_str());
    std::fs::create_dir_all(&old_dir).unwrap();

    // Local prefix was tampered to same-length [X, B], while remote install_old expects [A, C].
    let x = b"{\"x\":9}\n";
    let b = b"{\"b\":2}\n";
    let a = b"{\"a\":1}\n";
    let c = b"{\"c\":3}\n";
    let mut local_tampered = x.to_vec();
    local_tampered.extend_from_slice(b);
    let mut remote_seg = a.to_vec();
    remote_seg.extend_from_slice(c);
    std::fs::write(old_dir.join("000001.jsonl"), &local_tampered).unwrap();

    let ws_lock = store.lock_ws(Deadline::Never, None).unwrap();
    let install_old = vec![SegmentData {
        file: "000001.jsonl".to_owned(),
        bytes: remote_seg,
    }];
    let err = stage_rekey_locked(
        &ws_lock,
        &RekeyStageSpec {
            new_replica,
            next_binding_epoch: binding.binding_epoch + 1,
            archive_stamp: 101,
            clear_uncertain_push: RekeyClearUncertain::Keep,
            reemitted_lines: &[],
            install_old: &install_old,
            quarantine: &[],
            truncate_old: &[OldSegmentTruncate {
                file: "000001.jsonl".to_owned(),
                keep_len: x.len() as u64,
                orig_len: local_tampered.len() as u64,
            }],
            remove_old: &[],
        },
    )
    .unwrap_err();
    assert!(
        matches!(err, Error::Config(_))
            && err
                .to_string()
                .contains("retained prefix does not match staged remote segment"),
        "expected retained-prefix mismatch refusal, got {err}"
    );
    assert_eq!(
        std::fs::read(old_dir.join("000001.jsonl")).unwrap(),
        local_tampered
    );
}

#[test]
fn install_old_refuses_missing_expected_prior_and_propagates_destination_read_io_errors() {
    let tmp = tempfile::tempdir().unwrap();
    let settings = test_settings(tmp.path());
    let (binding, store) = install_board(
        &settings,
        "board-0195a3f1abcd",
        DEFAULT_BOARD_REF,
        ObjectFormat::Sha1,
        &BoardMeta::default(),
        "team",
        SetDefault::MakeDefaultIfFirst,
    );
    let old_replica = binding.replica;
    let new_replica = ReplicaId::parse("22334455").unwrap();
    let old_dir = store.dir().join(layout::EVENTS).join(old_replica.as_str());
    std::fs::create_dir_all(&old_dir).unwrap();

    let a = b"{\"a\":1}\n";
    let mut ab = a.to_vec();
    ab.extend_from_slice(b"{\"b\":2}\n");
    let seg_path = old_dir.join("000001.jsonl");
    std::fs::write(&seg_path, a).unwrap();

    let install_old = vec![SegmentData {
        file: "000001.jsonl".to_owned(),
        bytes: ab.clone(),
    }];
    {
        let mut tlock = store.lock_transport(Deadline::Never, None).unwrap();
        let mut ws_lock = store.lock_ws(Deadline::Never, None).unwrap();
        let _ = stage_rekey_locked(
            &ws_lock,
            &RekeyStageSpec {
                new_replica,
                next_binding_epoch: binding.binding_epoch + 1,
                archive_stamp: 102,
                clear_uncertain_push: RekeyClearUncertain::Keep,
                reemitted_lines: &[],
                install_old: &install_old,
                quarantine: &[],
                truncate_old: &[],
                remove_old: &[],
            },
        )
        .unwrap();
        let mut next = binding;
        next.replica = new_replica;
        next.binding_epoch += 1;
        ws_lock.replace_binding(&mut tlock, next).unwrap();
    }

    // 1. Removing the expected prior file before promotion must fail closed with Error::Config.
    std::fs::remove_file(&seg_path).unwrap();
    let missing_err = store.lock_ws(Deadline::Never, None).unwrap_err();
    assert!(
        matches!(missing_err, Error::Config(_))
            && missing_err
                .to_string()
                .contains("expected prior old-replica segment"),
        "expected missing-prior refusal, got {missing_err}"
    );
    assert!(!seg_path.exists());

    // 2. Unreadable existing destination must propagate Error::Io rather than silently overwriting.
    if !beadroll_test_support::skipped_as_root("chmod 000 permission checks") {
        std::fs::write(&seg_path, a).unwrap();
        std::fs::set_permissions(&seg_path, std::fs::Permissions::from_mode(0o000)).unwrap();
        let io_res = store.lock_ws(Deadline::Never, None);
        std::fs::set_permissions(&seg_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let io_err = io_res.unwrap_err();
        assert!(
            matches!(io_err, Error::Io(_)),
            "expected propagated destination read IoError, got {io_err}"
        );
        assert_eq!(std::fs::read(&seg_path).unwrap(), a);
    } else {
        std::fs::write(&seg_path, a).unwrap();
    }

    // 3. Restoring readability allows recovery to complete cleanly.
    let ws_lock = store.lock_ws(Deadline::Never, None).unwrap();
    assert_eq!(ws_lock.binding().replica, new_replica);
    assert_eq!(std::fs::read(&seg_path).unwrap(), ab);
}

#[test]
fn overlapping_truncate_or_remove_refuses_staging_when_local_already_equals_remote_target() {
    let tmp = tempfile::tempdir().unwrap();
    let settings = test_settings(tmp.path());
    let (binding, store) = install_board(
        &settings,
        "board-0195a3f1abcd",
        DEFAULT_BOARD_REF,
        ObjectFormat::Sha1,
        &BoardMeta::default(),
        "team",
        SetDefault::MakeDefaultIfFirst,
    );
    let old_replica = binding.replica;
    let new_replica = ReplicaId::parse("33445566").unwrap();
    let old_dir = store.dir().join(layout::EVENTS).join(old_replica.as_str());
    std::fs::create_dir_all(&old_dir).unwrap();

    // Local 000001.jsonl already equals [A, C] (same as remote install_old) before staging.
    let a = b"{\"a\":1}\n";
    let c = b"{\"c\":3}\n";
    let mut ac = a.to_vec();
    ac.extend_from_slice(c);
    std::fs::write(old_dir.join("000001.jsonl"), &ac).unwrap();

    let ws_lock = store.lock_ws(Deadline::Never, None).unwrap();
    let install_old = vec![SegmentData {
        file: "000001.jsonl".to_owned(),
        bytes: ac.clone(),
    }];
    let trunc_err = stage_rekey_locked(
        &ws_lock,
        &RekeyStageSpec {
            new_replica,
            next_binding_epoch: binding.binding_epoch + 1,
            archive_stamp: 103,
            clear_uncertain_push: RekeyClearUncertain::Keep,
            reemitted_lines: &[],
            install_old: &install_old,
            quarantine: &[],
            truncate_old: &[OldSegmentTruncate {
                file: "000001.jsonl".to_owned(),
                keep_len: a.len() as u64,
                orig_len: ac.len() as u64,
            }],
            remove_old: &[],
        },
    )
    .unwrap_err();
    assert!(
        matches!(trunc_err, Error::Config(_))
            && trunc_err
                .to_string()
                .contains("already matches staged remote segment without archival"),
        "expected truncate-target collision refusal, got {trunc_err}"
    );

    let rem_err = stage_rekey_locked(
        &ws_lock,
        &RekeyStageSpec {
            new_replica,
            next_binding_epoch: binding.binding_epoch + 1,
            archive_stamp: 104,
            clear_uncertain_push: RekeyClearUncertain::Keep,
            reemitted_lines: &[],
            install_old: &install_old,
            quarantine: &[],
            truncate_old: &[],
            remove_old: &["000001.jsonl".to_owned()],
        },
    )
    .unwrap_err();
    assert!(
        matches!(rem_err, Error::Config(_))
            && rem_err
                .to_string()
                .contains("already matches staged remote segment without archival"),
        "expected remove-target collision refusal, got {rem_err}"
    );
}
