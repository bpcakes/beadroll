use beadroll_core::board::{BoardJournal, DEFAULT_BOARD_REF, OldSegmentTruncate, SegmentData};
use beadroll_core::id::ReplicaId;
use beadroll_git::{Deadline, ObjectFormat};

use super::tests::{install_board, test_settings, test_settings_with_failpoints};
use super::*;
use crate::error::Error;
use crate::layout;

#[test]
fn recovery_verifies_staged_source_digest_before_promoting_or_touching_old_suffix() {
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
    let new_replica = ReplicaId::parse("44556677").unwrap();
    let old_dir = store.dir().join(layout::EVENTS).join(old_replica.as_str());
    std::fs::create_dir_all(&old_dir).unwrap();
    let orig_seg = b"{\"keep\":1}\n{\"suffix\":2}\n";
    std::fs::write(old_dir.join("000001.jsonl"), orig_seg).unwrap();

    let reemitted = b"{\"reemitted\":\"valid\"}\n".to_vec();
    {
        let mut tlock = store.lock_transport(Deadline::Never, None).unwrap();
        let mut ws_lock = store.lock_ws(Deadline::Never, None).unwrap();
        let _ = stage_rekey_locked(
            &ws_lock,
            &RekeyStageSpec {
                new_replica,
                next_binding_epoch: binding.binding_epoch + 1,
                archive_stamp: 123,
                clear_uncertain_push: RekeyClearUncertain::Keep,
                reemitted_lines: std::slice::from_ref(&reemitted),
                install_old: &[],
                quarantine: &[],
                truncate_old: &[OldSegmentTruncate {
                    file: "000001.jsonl".to_owned(),
                    keep_len: b"{\"keep\":1}\n".len() as u64,
                    orig_len: orig_seg.len() as u64,
                }],
                remove_old: &[],
            },
        )
        .unwrap();
        let mut next = binding;
        next.replica = new_replica;
        next.binding_epoch += 1;
        ws_lock.replace_binding(&mut tlock, next).unwrap();
    }

    // Corrupt/truncate the staged source file BEFORE recovery runs.
    let staged_seg = store
        .dir()
        .join(rekey_stage_dir_name(new_replica))
        .join("segments")
        .join("000001.jsonl");
    std::fs::write(&staged_seg, b"{\"truncated\":").unwrap();

    let err = store.lock_ws(Deadline::Never, None).unwrap_err();
    assert!(
        err.to_string().contains("does not match manifest digest"),
        "expected staged digest mismatch error, got {err}"
    );
    // Destination must NOT have been promoted and old replica suffix must remain completely untouched.
    assert!(
        !store
            .dir()
            .join(layout::EVENTS)
            .join(new_replica.as_str())
            .join("000001.jsonl")
            .exists()
    );
    assert_eq!(
        std::fs::read(old_dir.join("000001.jsonl")).unwrap(),
        orig_seg
    );
}

#[test]
fn unrelated_rekey_done_directory_is_preserved_across_ws_lock() {
    let tmp = tempfile::tempdir().unwrap();
    let settings = test_settings(tmp.path());
    let (_binding, store) = install_board(
        &settings,
        "board-0195a3f1abcd",
        DEFAULT_BOARD_REF,
        ObjectFormat::Sha1,
        &BoardMeta::default(),
        "team",
        SetDefault::MakeDefaultIfFirst,
    );

    let unrelated = store.dir().join(".rekey-done-backup");
    std::fs::create_dir_all(&unrelated).unwrap();
    let note = unrelated.join("keep.txt");
    std::fs::write(&note, b"operator backup").unwrap();

    assert!(
        !store.has_pending_rekey().unwrap(),
        "non-ReplicaId .rekey-done-* directory must not look like pending rekey"
    );
    let _ws_lock = store.lock_ws(Deadline::Never, None).unwrap();
    assert!(unrelated.is_dir());
    assert_eq!(std::fs::read(&note).unwrap(), b"operator backup");
}

#[test]
fn long_valid_segment_filename_stages_and_recovers_within_name_max() {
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
    let new_replica = ReplicaId::parse("55667788").unwrap();
    let old_dir = store.dir().join(layout::EVENTS).join(old_replica.as_str());
    std::fs::create_dir_all(&old_dir).unwrap();

    // Full 255-byte POSIX NAME_MAX segment stem (249 digits + ".jsonl" = 255 bytes): both
    // archive names AND PreparedBoardFile temp names must stay within 255 bytes across recovery.
    let long_seg = format!("{}.jsonl", "0".repeat(248) + "1");
    assert_eq!(long_seg.len(), 255);
    let kept = b"{\"keep\":1}\n";
    let suff = b"{\"suff\":2}\n";
    let mut full = kept.to_vec();
    full.extend_from_slice(suff);
    std::fs::write(old_dir.join(&long_seg), &full).unwrap();

    let quarantine = StagedQuarantineFile {
        source_segment: long_seg.clone(),
        bytes: b"{\"q\":1}\n".to_vec(),
    };
    {
        let mut tlock = store.lock_transport(Deadline::Never, None).unwrap();
        let mut ws_lock = store.lock_ws(Deadline::Never, None).unwrap();
        let _ = stage_rekey_locked(
            &ws_lock,
            &RekeyStageSpec {
                new_replica,
                next_binding_epoch: binding.binding_epoch + 1,
                archive_stamp: 1_700_000_000_000_000_000,
                clear_uncertain_push: RekeyClearUncertain::Keep,
                reemitted_lines: &[],
                install_old: &[],
                quarantine: std::slice::from_ref(&quarantine),
                truncate_old: &[OldSegmentTruncate {
                    file: long_seg.clone(),
                    keep_len: kept.len() as u64,
                    orig_len: full.len() as u64,
                }],
                remove_old: &[],
            },
        )
        .unwrap();
        let mut next = binding;
        next.replica = new_replica;
        next.binding_epoch += 1;
        ws_lock.replace_binding(&mut tlock, next).unwrap();
    }

    let ws_lock = store.lock_ws(Deadline::Never, None).unwrap();
    assert_eq!(ws_lock.binding().replica, new_replica);
    assert_eq!(std::fs::read(old_dir.join(&long_seg)).unwrap(), kept);
    let archives: Vec<String> = std::fs::read_dir(&old_dir)
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|name| name.contains(".fork-"))
        .collect();
    assert_eq!(archives.len(), 2);
    assert!(archives.iter().all(|name| name.len() <= 255));
}

#[test]
fn staged_old_replica_install_segments_recover_idempotently_across_crashes() {
    let tmp = tempfile::tempdir().unwrap();
    let settings =
        test_settings_with_failpoints(tmp.path(), Some("rekey.before-cleanup@nth(1)=error(IO)"));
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
    let new_replica = ReplicaId::parse("66778899").unwrap();
    let old_dir = store.dir().join(layout::EVENTS).join(old_replica.as_str());
    std::fs::create_dir_all(&old_dir).unwrap();

    // Local has [A, B, C] in 000001.jsonl; remote rotated to [A] in 000001 and [B] in 000002.
    let a = b"{\"a\":1}\n";
    let b = b"{\"b\":2}\n";
    let c = b"{\"c\":3}\n";
    let mut local_seg1 = a.to_vec();
    local_seg1.extend_from_slice(b);
    local_seg1.extend_from_slice(c);
    std::fs::write(old_dir.join("000001.jsonl"), &local_seg1).unwrap();

    let reemitted = b"{\"c_reemitted\":3}\n".to_vec();
    let install_old = vec![SegmentData {
        file: "000002.jsonl".to_owned(),
        bytes: b.to_vec(),
    }];
    {
        let mut tlock = store.lock_transport(Deadline::Never, None).unwrap();
        let mut ws_lock = store.lock_ws(Deadline::Never, None).unwrap();
        let _ = stage_rekey_locked(
            &ws_lock,
            &RekeyStageSpec {
                new_replica,
                next_binding_epoch: binding.binding_epoch + 1,
                archive_stamp: 55,
                clear_uncertain_push: RekeyClearUncertain::Keep,
                reemitted_lines: std::slice::from_ref(&reemitted),
                install_old: &install_old,
                quarantine: &[],
                truncate_old: &[OldSegmentTruncate {
                    file: "000001.jsonl".to_owned(),
                    keep_len: a.len() as u64,
                    orig_len: local_seg1.len() as u64,
                }],
                remove_old: &[],
            },
        )
        .unwrap();
        let mut next = binding;
        next.replica = new_replica;
        next.binding_epoch += 1;
        ws_lock.replace_binding(&mut tlock, next).unwrap();
    }

    // Crash right after promoting new_replica + old_segments, before retiring stage dir.
    assert!(store.lock_ws(Deadline::Never, None).is_err());
    assert_eq!(std::fs::read(old_dir.join("000001.jsonl")).unwrap(), a);
    assert_eq!(std::fs::read(old_dir.join("000002.jsonl")).unwrap(), b);

    // Next lock_ws resumes idempotently and cleans up staging.
    let ws_lock = store.lock_ws(Deadline::Never, None).unwrap();
    assert_eq!(ws_lock.binding().replica, new_replica);
    assert_eq!(std::fs::read(old_dir.join("000001.jsonl")).unwrap(), a);
    assert_eq!(std::fs::read(old_dir.join("000002.jsonl")).unwrap(), b);
    assert!(!store.has_pending_rekey().unwrap());
}

#[test]
fn load_board_projection_locked_into_rejects_non_empty_journal() {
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
    let ws_lock = store.lock_ws(Deadline::Never, None).unwrap();
    let mut journal = BoardJournal::new();
    journal.add_segment(
        b"{\"v\":2,\"id\":\"01950000-0001-7000-8000-000000000001\",\"replica\":\"a1b2c3d4\",\"deps\":[],\"actor\":{\"name\":\"alice\"},\"op\":\"thread_open\",\"target\":\"01950000-0001-7000-8000-000000000001\",\"data\":{\"channel\":\"alpha\",\"body\":\"stale\",\"kind\":\"fyi\"}}\n",
        binding.replica,
        "stale",
    );
    let err = load_board_projection_locked_into(&ws_lock, &mut journal).unwrap_err();
    assert!(matches!(err, Error::Validation(_)));
}

#[test]
fn install_old_refuses_unexpected_destination_contents_instead_of_overwriting() {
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
    let new_replica = ReplicaId::parse("778899aa").unwrap();
    let old_dir = store.dir().join(layout::EVENTS).join(old_replica.as_str());
    std::fs::create_dir_all(&old_dir).unwrap();

    // Local has prefix [A]; remote extends 000001.jsonl to [A, B] without truncate/remove.
    let a = b"{\"a\":1}\n";
    let mut ab = a.to_vec();
    ab.extend_from_slice(b"{\"b\":2}\n");
    std::fs::write(old_dir.join("000001.jsonl"), a).unwrap();

    let install_old = vec![SegmentData {
        file: "000001.jsonl".to_owned(),
        bytes: ab,
    }];
    {
        let mut tlock = store.lock_transport(Deadline::Never, None).unwrap();
        let mut ws_lock = store.lock_ws(Deadline::Never, None).unwrap();
        let _ = stage_rekey_locked(
            &ws_lock,
            &RekeyStageSpec {
                new_replica,
                next_binding_epoch: binding.binding_epoch + 1,
                archive_stamp: 77,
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

    // Mutate destination to unexpected bytes BEFORE recovery promotes the staged file.
    let tampered = b"{\"a\":1}\n{\"unexpected\":9}\n";
    std::fs::write(old_dir.join("000001.jsonl"), tampered).unwrap();

    let err = store.lock_ws(Deadline::Never, None).unwrap_err();
    let msg = err.to_string();
    assert!(
        matches!(err, Error::Config(_))
            && msg.contains("refusing to overwrite")
            && msg.contains("manifest target (")
            && msg.contains("expected prior (8 bytes, sha256 "),
        "expected unexpected-content refusal with target and prior digests, got {msg}"
    );
    assert_eq!(
        std::fs::read(old_dir.join("000001.jsonl")).unwrap(),
        tampered
    );
}

#[test]
fn install_old_overlapping_truncate_and_remove_recovers_idempotently_across_crash() {
    let tmp = tempfile::tempdir().unwrap();
    let settings =
        test_settings_with_failpoints(tmp.path(), Some("rekey.before-cleanup@nth(1)=error(IO)"));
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
    let new_replica = ReplicaId::parse("8899aabb").unwrap();
    let old_dir = store.dir().join(layout::EVENTS).join(old_replica.as_str());
    std::fs::create_dir_all(&old_dir).unwrap();

    // Local 000001 = [A, B, C] (truncate to [A], then install [A, X]);
    // Local 000002 = [D] (remove & archive [D], then install [B]).
    let a = b"{\"a\":1}\n";
    let b = b"{\"b\":2}\n";
    let c = b"{\"c\":3}\n";
    let d = b"{\"d\":4}\n";
    let x = b"{\"x\":5}\n";
    let mut local_1 = a.to_vec();
    local_1.extend_from_slice(b);
    local_1.extend_from_slice(c);
    let mut remote_1 = a.to_vec();
    remote_1.extend_from_slice(x);
    std::fs::write(old_dir.join("000001.jsonl"), &local_1).unwrap();
    std::fs::write(old_dir.join("000002.jsonl"), d).unwrap();

    let install_old = vec![
        SegmentData {
            file: "000001.jsonl".to_owned(),
            bytes: remote_1.clone(),
        },
        SegmentData {
            file: "000002.jsonl".to_owned(),
            bytes: b.to_vec(),
        },
    ];
    {
        let mut tlock = store.lock_transport(Deadline::Never, None).unwrap();
        let mut ws_lock = store.lock_ws(Deadline::Never, None).unwrap();
        let _ = stage_rekey_locked(
            &ws_lock,
            &RekeyStageSpec {
                new_replica,
                next_binding_epoch: binding.binding_epoch + 1,
                archive_stamp: 88,
                clear_uncertain_push: RekeyClearUncertain::Keep,
                reemitted_lines: &[],
                install_old: &install_old,
                quarantine: &[],
                truncate_old: &[OldSegmentTruncate {
                    file: "000001.jsonl".to_owned(),
                    keep_len: a.len() as u64,
                    orig_len: local_1.len() as u64,
                }],
                remove_old: &["000002.jsonl".to_owned()],
            },
        )
        .unwrap();
        let mut next = binding;
        next.replica = new_replica;
        next.binding_epoch += 1;
        ws_lock.replace_binding(&mut tlock, next).unwrap();
    }

    // Crash right after promotion, before retiring staging dir.
    assert!(store.lock_ws(Deadline::Never, None).is_err());
    assert_eq!(
        std::fs::read(old_dir.join("000001.jsonl")).unwrap(),
        remote_1
    );
    assert_eq!(std::fs::read(old_dir.join("000002.jsonl")).unwrap(), b);

    // Retry resumes idempotently across both overlapping truncate+install and remove+install.
    let ws_lock = store.lock_ws(Deadline::Never, None).unwrap();
    assert_eq!(ws_lock.binding().replica, new_replica);
    assert_eq!(
        std::fs::read(old_dir.join("000001.jsonl")).unwrap(),
        remote_1
    );
    assert_eq!(std::fs::read(old_dir.join("000002.jsonl")).unwrap(), b);
    assert!(!store.has_pending_rekey().unwrap());
}
