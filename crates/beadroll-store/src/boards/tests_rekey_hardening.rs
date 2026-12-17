use beadroll_core::board::{DEFAULT_BOARD_REF, OldSegmentTruncate};
use beadroll_core::id::ReplicaId;
use beadroll_git::{Deadline, ObjectFormat};

use super::tests::{install_board, test_settings};
use super::*;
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

    // 230-digit segment stem + ".jsonl" = 236 bytes (valid segment name; naive ".fork-<19-digit>"
    // would exceed 255-byte POSIX NAME_MAX and brick committed recovery).
    let long_seg = format!("{}.jsonl", "0".repeat(229) + "1");
    assert_eq!(long_seg.len(), 236);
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
