use beadroll_core::board::{
    ActorMeta, BoardEvent, BoardOp, DEFAULT_BOARD_REF, DEFAULT_THREAD_KIND, OldSegmentTruncate,
    encode_board_event,
};
use beadroll_core::id::{EventId, ReplicaId};
use beadroll_git::{Deadline, ObjectFormat};

use super::tests::{install_board, test_settings, test_settings_with_failpoints};
use super::*;
use crate::error::Error;
use crate::layout;

#[test]
fn readonly_projection_rejects_half_promoted_rekey_until_recovery_finishes() {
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
    let old_id = EventId::from_u128(0x0195_0000_0001_7000_8000_0000_0000_0001);
    let new_id = EventId::from_u128(0x0195_0000_0001_7000_8000_0000_0000_0002);
    let old_line = encode_board_event(&BoardEvent {
        id: old_id,
        replica: old_replica,
        deps: vec![],
        actor: ActorMeta::named("alice"),
        op: BoardOp::ThreadOpen {
            channel: "alpha".to_owned(),
            body: "only once".to_owned(),
            kind: DEFAULT_THREAD_KIND.to_owned(),
            awaiting: vec![],
        },
    })
    .unwrap();
    let new_line = encode_board_event(&BoardEvent {
        id: new_id,
        replica: new_replica,
        deps: vec![],
        actor: ActorMeta::named("alice"),
        op: BoardOp::ThreadOpen {
            channel: "alpha".to_owned(),
            body: "only once".to_owned(),
            kind: DEFAULT_THREAD_KIND.to_owned(),
            awaiting: vec![],
        },
    })
    .unwrap();

    {
        let mut tlock = store.lock_transport(Deadline::Never, None).unwrap();
        let mut ws_lock = store.lock_ws(Deadline::Never, None).unwrap();
        append_board_events_locked(&ws_lock, &[old_line]).unwrap();
        let _staged = stage_rekey_locked(
            &ws_lock,
            &RekeyStageSpec {
                new_replica,
                next_binding_epoch: binding.binding_epoch + 1,
                archive_stamp: 201,
                clear_uncertain_push: RekeyClearUncertain::Keep,
                reemitted_lines: &[new_line],
                install_old: &[],
                quarantine: &[],
                truncate_old: &[],
                remove_old: &["000001.jsonl".to_owned()],
            },
        )
        .unwrap();
        let mut next = binding.clone();
        next.replica = new_replica;
        next.binding_epoch += 1;
        ws_lock.replace_binding(&mut tlock, next).unwrap();
    }

    let fp_store = BoardStore::open(
        test_settings_with_failpoints(tmp.path(), Some("rekey.after-promote-segments=error(IO)")),
        store.dir_name(),
        &binding.generation,
    )
    .unwrap();
    assert!(fp_store.lock_ws(Deadline::Never, None).is_err());

    let ro_err = load_board_projection_readonly(&store).unwrap_err();
    assert!(
        matches!(ro_err, Error::Config(_)) && ro_err.to_string().contains("unfinished rekey"),
        "expected unfinished-rekey refusal on readonly load, got {ro_err}"
    );

    let _ws_lock = store.lock_ws(Deadline::Never, None).unwrap();
    let proj = load_board_projection_readonly(&store).unwrap();
    assert_eq!(proj.threads().len(), 1);
    assert!(proj.thread(new_id).is_some());
}

#[test]
fn rekey_retry_flushes_archive_and_store_dirs_before_destructive_cleanup() {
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
    let seg_bytes = b"{\"orig\":1}\n";
    let seg_path = old_dir.join("000001.jsonl");
    std::fs::write(&seg_path, seg_bytes).unwrap();

    {
        let mut tlock = store.lock_transport(Deadline::Never, None).unwrap();
        let mut ws_lock = store.lock_ws(Deadline::Never, None).unwrap();
        let _staged = stage_rekey_locked(
            &ws_lock,
            &RekeyStageSpec {
                new_replica,
                next_binding_epoch: binding.binding_epoch + 1,
                archive_stamp: 301,
                clear_uncertain_push: RekeyClearUncertain::Keep,
                reemitted_lines: &[],
                install_old: &[],
                quarantine: &[],
                truncate_old: &[],
                remove_old: &["000001.jsonl".to_owned()],
            },
        )
        .unwrap();
        let mut next = binding.clone();
        next.replica = new_replica;
        next.binding_epoch += 1;
        ws_lock.replace_binding(&mut tlock, next).unwrap();
    }

    // 1. Existing archive on retry must flush its parent directory BEFORE unlinking 000001.jsonl.
    let archive_name = "000001.jsonl.fork-301";
    std::fs::write(old_dir.join(archive_name), seg_bytes).unwrap();
    let archive_fp = format!("dir-flush:{archive_name}=errno(EIO)");
    let fp_archive = BoardStore::open(
        test_settings_with_failpoints(tmp.path(), Some(&archive_fp)),
        store.dir_name(),
        &binding.generation,
    )
    .unwrap();
    assert!(fp_archive.lock_ws(Deadline::Never, None).is_err());
    assert!(
        seg_path.exists(),
        "original segment must not be unlinked when archive dir-flush fails on retry"
    );

    // 2. Retiring `.rekey-<R>` -> `.rekey-done-<R>` interrupted at dir-flush must re-flush
    //    `store_dir` on retry BEFORE deleting `.rekey-done-<R>` contents.
    let done_name = rekey_cleanup_dir_name(new_replica);
    let retire_fp = format!("dir-flush:{done_name}@always=errno(EIO)");
    let fp_retire = BoardStore::open(
        test_settings_with_failpoints(tmp.path(), Some(&retire_fp)),
        store.dir_name(),
        &binding.generation,
    )
    .unwrap();
    assert!(fp_retire.lock_ws(Deadline::Never, None).is_err());
    let done_manifest = store.dir().join(&done_name).join("manifest.json");
    assert!(done_manifest.exists());

    assert!(fp_retire.lock_ws(Deadline::Never, None).is_err());
    assert!(
        done_manifest.exists(),
        "tombstone contents must not be deleted before store dir-flush succeeds on retry"
    );

    let _ws_lock = store.lock_ws(Deadline::Never, None).unwrap();
    assert!(!store.dir().join(&done_name).exists());
}

#[test]
fn staging_and_manifest_reject_duplicate_and_overlapping_old_cleanup_entries() {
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
    let old_dir = store
        .dir()
        .join(layout::EVENTS)
        .join(binding.replica.as_str());
    std::fs::create_dir_all(&old_dir).unwrap();
    let payload = b"{\"a\":1}\n{\"b\":2}\n";
    std::fs::write(old_dir.join("000001.jsonl"), payload).unwrap();

    let new_replica = ReplicaId::parse("66778899").unwrap();
    {
        let ws_lock = store.lock_ws(Deadline::Never, None).unwrap();
        let dup_rem = stage_rekey_locked(
            &ws_lock,
            &RekeyStageSpec {
                new_replica,
                next_binding_epoch: binding.binding_epoch + 1,
                archive_stamp: 401,
                clear_uncertain_push: RekeyClearUncertain::Keep,
                reemitted_lines: &[],
                install_old: &[],
                quarantine: &[],
                truncate_old: &[],
                remove_old: &["000001.jsonl".to_owned(), "000001.jsonl".to_owned()],
            },
        )
        .unwrap_err();
        assert!(matches!(dup_rem, Error::Config(_)));

        let overlap = stage_rekey_locked(
            &ws_lock,
            &RekeyStageSpec {
                new_replica,
                next_binding_epoch: binding.binding_epoch + 1,
                archive_stamp: 402,
                clear_uncertain_push: RekeyClearUncertain::Keep,
                reemitted_lines: &[],
                install_old: &[],
                quarantine: &[],
                truncate_old: &[OldSegmentTruncate {
                    file: "000001.jsonl".to_owned(),
                    keep_len: 8,
                    orig_len: payload.len() as u64,
                }],
                remove_old: &["000001.jsonl".to_owned()],
            },
        )
        .unwrap_err();
        assert!(matches!(overlap, Error::Config(_)));

        let bad_name = stage_rekey_locked(
            &ws_lock,
            &RekeyStageSpec {
                new_replica,
                next_binding_epoch: binding.binding_epoch + 1,
                archive_stamp: 403,
                clear_uncertain_push: RekeyClearUncertain::Keep,
                reemitted_lines: &[],
                install_old: &[],
                quarantine: &[],
                truncate_old: &[],
                remove_old: &["not-a-segment.txt".to_owned()],
            },
        )
        .unwrap_err();
        assert!(matches!(bad_name, Error::Config(_)));
    }
}

#[test]
fn manifest_validation_rejects_duplicate_remove_old_entries() {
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
    let old_dir = store
        .dir()
        .join(layout::EVENTS)
        .join(binding.replica.as_str());
    std::fs::create_dir_all(&old_dir).unwrap();
    std::fs::write(old_dir.join("000001.jsonl"), b"{\"a\":1}\n{\"b\":2}\n").unwrap();

    let new_replica = ReplicaId::parse("66778899").unwrap();
    let stage_dir = store.dir().join(rekey_stage_dir_name(new_replica));
    {
        let mut tlock = store.lock_transport(Deadline::Never, None).unwrap();
        let mut ws_lock = store.lock_ws(Deadline::Never, None).unwrap();
        let _staged = stage_rekey_locked(
            &ws_lock,
            &RekeyStageSpec {
                new_replica,
                next_binding_epoch: binding.binding_epoch + 1,
                archive_stamp: 404,
                clear_uncertain_push: RekeyClearUncertain::Keep,
                reemitted_lines: &[],
                install_old: &[],
                quarantine: &[],
                truncate_old: &[],
                remove_old: &["000001.jsonl".to_owned()],
            },
        )
        .unwrap();
        let manifest_path = stage_dir.join("manifest.json");
        let text = std::fs::read_to_string(&manifest_path).unwrap();
        let sha = "a".repeat(64);
        let dup_json = format!(
            "{{\"version\":2,\"old_replica\":\"{}\",\"new_replica\":\"{new_replica}\",\"binding_epoch\":{},\"clear_uncertain_push\":false,\"segments\":[],\"install_old\":[],\"quarantine\":[],\"truncate_old\":[],\"remove_old\":[{{\"file\":\"000001.jsonl\",\"archive_name\":\"000001.jsonl.fork-404\",\"orig_len\":16,\"archive_sha256\":\"{sha}\"}},{{\"file\":\"000001.jsonl\",\"archive_name\":\"000001.jsonl.fork-404-1\",\"orig_len\":16,\"archive_sha256\":\"{sha}\"}}]}}",
            binding.replica,
            binding.binding_epoch + 1
        );
        assert_ne!(text, dup_json);
        std::fs::write(&manifest_path, dup_json).unwrap();
        let mut next = binding;
        next.replica = new_replica;
        next.binding_epoch += 1;
        ws_lock.replace_binding(&mut tlock, next).unwrap();
    }
    let manifest_err = store.lock_ws(Deadline::Never, None).unwrap_err();
    assert!(
        matches!(manifest_err, Error::Config(_)) && manifest_err.to_string().contains("remove_old"),
        "expected duplicate remove_old manifest error, got {manifest_err}"
    );
}
