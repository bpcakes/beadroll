use std::collections::BTreeMap;
use std::os::unix::fs::MetadataExt as _;

use beadroll_core::board::{
    BOARD_MAX_EVENT_BYTES, BoardJournal, DEFAULT_BOARD_REF, OldSegmentTruncate, SegmentData,
};
use beadroll_core::id::ReplicaId;
use beadroll_git::{Deadline, ObjectFormat};

use super::tests::{install_board, test_settings, test_settings_with_failpoints};
use super::*;
use crate::error::Error;
use crate::layout;

#[test]
fn empty_board_appends_repair_only_and_cancelled_appends_do_not_commit() {
    let tmp = tempfile::tempdir().unwrap();
    let mut settings = (*test_settings(tmp.path())).clone();
    let cancel = std::sync::Arc::new(beadroll_git::Cancel::new().unwrap());
    settings.git = settings.git.tighten_limits(Deadline::Never, Some(&cancel));
    let (_, store) = install_board(
        &settings.into(),
        "board-0195a3f1abcd",
        DEFAULT_BOARD_REF,
        ObjectFormat::Sha1,
        &BoardMeta::default(),
        "team",
        SetDefault::MakeDefaultIfFirst,
    );
    let ws_lock = store.lock_ws(Deadline::Never, None).unwrap();
    let path = append_board_events_locked(&ws_lock, &[]).unwrap();
    assert!(!path.exists());
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, b"{}\n{").unwrap();
    assert_eq!(append_board_events_locked(&ws_lock, &[]).unwrap(), path);
    assert_eq!(std::fs::read(&path).unwrap(), b"{}\n");
    cancel.cancel();
    assert_eq!(
        append_board_events_locked(&ws_lock, &[b"{}\n".to_vec()]),
        Err(Error::Cancelled)
    );
    assert_eq!(std::fs::read(path).unwrap(), b"{}\n");
    assert!(!ws_lock.workspace().committed());
}

#[test]
fn board_append_validates_repairs_bounded_tail_and_rotates() {
    let tmp = tempfile::tempdir().unwrap();
    let mut base = (*test_settings(tmp.path())).clone();
    base.rotate_bytes = 24;
    let settings = std::sync::Arc::new(base);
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
    // Reject missing LF, embedded LF, and oversized lines before touching disk.
    assert!(matches!(
        append_board_events_locked(&ws_lock, &[b"{}".to_vec()]),
        Err(Error::Validation(_))
    ));
    assert!(matches!(
        append_board_events_locked(&ws_lock, &[b"{}\n{}\n".to_vec()]),
        Err(Error::Validation(_))
    ));
    let mut oversized = vec![b'a'; BOARD_MAX_EVENT_BYTES];
    oversized.push(b'\n');
    assert!(matches!(
        append_board_events_locked(&ws_lock, &[oversized]),
        Err(Error::Validation(_))
    ));

    let seg1 = append_board_events_locked(&ws_lock, &[b"{\"k\":1}\n".to_vec()]).unwrap();
    assert!(seg1.ends_with("000001.jsonl"));
    assert_eq!(std::fs::metadata(&seg1).unwrap().mode() & 0o777, 0o600);

    // Inject a torn tail; next board append repairs via bounded classifier and keeps valid prefix.
    std::fs::write(&seg1, b"{\"k\":1}\n{\"broken\":").unwrap();
    let seg_after =
        append_board_events_locked(&ws_lock, &[b"{\"k\":2,\"pad\":\"0123456789\"}\n".to_vec()])
            .unwrap();
    assert_eq!(seg_after, seg1);
    let content = std::fs::read(&seg1).unwrap();
    assert_eq!(content, b"{\"k\":1}\n{\"k\":2,\"pad\":\"0123456789\"}\n");
    let seg_dir = store
        .dir()
        .join(layout::EVENTS)
        .join(binding.replica.as_str());
    let has_torn = std::fs::read_dir(&seg_dir)
        .unwrap()
        .filter_map(Result::ok)
        .any(|e| e.file_name().to_string_lossy().contains(".torn-"));
    assert!(has_torn, "torn tail should be archived");

    // Next append rotates because seg1 >= rotate_bytes (24).
    let seg2 = append_board_events_locked(&ws_lock, &[b"{\"k\":3}\n".to_vec()]).unwrap();
    assert!(seg2.ends_with("000002.jsonl"));
}

#[test]
fn segment_repair_checks_all_names_first_and_preserves_caller_buffer_order() {
    let tmp = tempfile::tempdir().unwrap();
    let (_, store) = install_board(
        &test_settings(tmp.path()),
        "board-0195a3f1abcd",
        DEFAULT_BOARD_REF,
        ObjectFormat::Sha1,
        &BoardMeta::default(),
        "team",
        SetDefault::MakeDefaultIfFirst,
    );
    let lock = store.lock_ws(Deadline::Never, None).unwrap();
    let ws = lock.workspace();
    let replica = lock.binding().replica;
    let folder = ws.events_dir.join(replica.as_str());
    std::fs::create_dir_all(&folder).unwrap();
    let first = folder.join("000001.jsonl");
    let second = folder.join("000002.jsonl");
    let link = folder.join("000003.jsonl");
    std::fs::write(&second, b"{}\n{").unwrap();
    std::fs::write(&first, b"{}").unwrap();
    std::os::unix::fs::symlink(&first, &link).unwrap();
    let err = read_board_replica_segments_with_repair_nofollow(ws, replica).unwrap_err();
    let all_err = read_board_segments_with_repair_nofollow(ws).unwrap_err();
    assert_eq!(err.to_string(), all_err.to_string());
    assert!(err.to_string().contains(&link.display().to_string()));
    assert_eq!(std::fs::read(&first).unwrap(), b"{}");
    std::fs::remove_file(link).unwrap();

    let segment = |file: &str| SegmentData {
        file: file.to_owned(),
        bytes: b"{}\n".to_vec(),
    };
    let mut single = vec![segment("000003.jsonl")];
    let mut all = BTreeMap::from([(replica, single.clone())]);
    read_board_replica_segments_with_repair_nofollow_into(ws, replica, &mut single).unwrap();
    assert_eq!(
        single,
        ["000003.jsonl", "000001.jsonl", "000002.jsonl"].map(segment)
    );
    std::fs::write(&second, b"{}\n{").unwrap();
    read_board_segments_with_repair_nofollow_into(ws, &mut all).unwrap();
    assert_eq!(
        all[&replica],
        ["000001.jsonl", "000002.jsonl", "000003.jsonl"].map(segment)
    );
}

#[test]
fn uncommitted_rekey_staging_is_cleaned_on_next_ws_lock_without_mutating_events() {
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
    let new_replica = ReplicaId::parse("11223344").unwrap();
    let line = b"{\"v\":2}\n".to_vec();

    let stage_dir = {
        let ws_lock = store.lock_ws(Deadline::Never, None).unwrap();
        stage_rekey_locked(
            &ws_lock,
            &RekeyStageSpec {
                new_replica,
                next_binding_epoch: binding.binding_epoch + 1,
                archive_stamp: 1_700_000_000_000_000_000,
                clear_uncertain_push: RekeyClearUncertain::Keep,
                reemitted_lines: std::slice::from_ref(&line),
                install_old: &[],
                quarantine: &[],
                truncate_old: &[],
                remove_old: &[],
            },
        )
        .unwrap()
        .expect("staged dir")
    };
    assert!(stage_dir.is_dir());

    // Simulate crash BEFORE binding.json swap: next lock_ws cleans uncommitted staging dir.
    let ws_lock = store.lock_ws(Deadline::Never, None).unwrap();
    assert_eq!(ws_lock.binding().replica, binding.replica);
    assert!(!stage_dir.exists());
    assert!(
        !store
            .dir()
            .join(layout::EVENTS)
            .join(new_replica.as_str())
            .exists()
    );
}

#[test]
fn committed_rekey_resumes_idempotently_after_mid_promotion_and_before_cleanup_crashes() {
    let tmp = tempfile::tempdir().unwrap();
    let settings = test_settings_with_failpoints(
        tmp.path(),
        Some(
            "rekey.after-promote-segments@nth(1)=error(IO);rekey.before-cleanup@nth(1)=error(IO);rekey.after-retire-stage@nth(1)=error(IO);rekey.mid-cleanup@nth(1)=error(IO)",
        ),
    );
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
    let kept_prefix = b"{\"keep\":1}\n";
    let dropped_suffix = b"{\"drop\":2}\n";
    let mut seg1_bytes = kept_prefix.to_vec();
    seg1_bytes.extend_from_slice(dropped_suffix);
    std::fs::write(old_dir.join("000001.jsonl"), &seg1_bytes).unwrap();
    std::fs::write(old_dir.join("000002.jsonl"), b"{\"drop\":3}\n").unwrap();

    let reemitted = b"{\"reemitted\":1}\n".to_vec();
    let quarantine = StagedQuarantineFile {
        source_segment: "000001.jsonl".to_owned(),
        bytes: b"{\"vanished\":1}\n".to_vec(),
    };
    let stage_dir = {
        let mut tlock = store.lock_transport(Deadline::Never, None).unwrap();
        let mut ws_lock = store.lock_ws(Deadline::Never, None).unwrap();
        let staged = stage_rekey_locked(
            &ws_lock,
            &RekeyStageSpec {
                new_replica,
                next_binding_epoch: binding.binding_epoch + 1,
                archive_stamp: 99,
                clear_uncertain_push: RekeyClearUncertain::Keep,
                reemitted_lines: std::slice::from_ref(&reemitted),
                install_old: &[],
                quarantine: std::slice::from_ref(&quarantine),
                truncate_old: &[OldSegmentTruncate {
                    file: "000001.jsonl".to_owned(),
                    keep_len: kept_prefix.len() as u64,
                    orig_len: seg1_bytes.len() as u64,
                }],
                remove_old: &["000002.jsonl".to_owned()],
            },
        )
        .unwrap()
        .expect("staged dir");

        let mut next = binding;
        next.replica = new_replica;
        next.binding_epoch += 1;
        ws_lock.replace_binding(&mut tlock, next).unwrap();
        staged
    };

    // Crash 1: fails right after promoting segments/.
    assert!(store.lock_ws(Deadline::Never, None).is_err());
    assert!(stage_dir.is_dir());
    let new_seg = store
        .dir()
        .join(layout::EVENTS)
        .join(new_replica.as_str())
        .join("000001.jsonl");
    assert_eq!(std::fs::read(&new_seg).unwrap(), reemitted);

    // Crash 2: resumes past already-promoted segments, applies quarantine + truncate/remove, fails before cleanup.
    assert!(store.lock_ws(Deadline::Never, None).is_err());
    assert!(stage_dir.is_dir());
    assert_old_cleanup_complete(&old_dir, kept_prefix, dropped_suffix, &quarantine.bytes);

    // Crash 3: fails right after renaming `.rekey-<new>` -> `.rekey-done-<new>`.
    let done_dir = store.dir().join(rekey_cleanup_dir_name(new_replica));
    assert!(store.lock_ws(Deadline::Never, None).is_err());
    assert!(!stage_dir.exists());
    assert!(done_dir.is_dir());

    // Crash 4: fails mid-cleanup after manifest.json inside `.rekey-done-<new>` has been deleted
    // and before rmdir — store must NOT brick on next open.
    assert!(store.lock_ws(Deadline::Never, None).is_err());
    assert!(done_dir.is_dir());
    assert!(!done_dir.join("manifest.json").exists());

    // Final open completes cleanup idempotently.
    let ws_lock = store.lock_ws(Deadline::Never, None).unwrap();
    assert_eq!(ws_lock.binding().replica, new_replica);
    assert!(!stage_dir.exists());
    assert!(!done_dir.exists());
    assert_eq!(std::fs::read(&new_seg).unwrap(), reemitted);
}

fn assert_old_cleanup_complete(
    old_dir: &std::path::Path,
    kept_prefix: &[u8],
    dropped_suffix: &[u8],
    quarantine_bytes: &[u8],
) {
    assert_eq!(
        std::fs::read(old_dir.join("000001.jsonl")).unwrap(),
        kept_prefix
    );
    assert_eq!(
        std::fs::read(old_dir.join("000001.jsonl.fork-99-suffix")).unwrap(),
        dropped_suffix
    );
    assert!(!old_dir.join("000002.jsonl").exists());
    assert_eq!(
        std::fs::read(old_dir.join("000002.jsonl.fork-99")).unwrap(),
        b"{\"drop\":3}\n"
    );
    assert_eq!(
        std::fs::read(old_dir.join("000001.jsonl.fork-99-quarantined")).unwrap(),
        quarantine_bytes
    );
}

#[test]
fn a_failed_cache_write_preserves_the_replayed_projection_and_journal() {
    let tmp = tempfile::tempdir().unwrap();
    let mut base = (*test_settings(tmp.path())).clone();
    base.build = Some("test-build".to_owned());
    let settings = std::sync::Arc::new(base);
    let (_binding, store) = install_board(
        &settings,
        "board-0195a3f1abcd",
        DEFAULT_BOARD_REF,
        ObjectFormat::Sha1,
        &BoardMeta::default(),
        "team",
        SetDefault::MakeDefaultIfFirst,
    );

    // Replace board-projection with a directory so cache write fails cleanly.
    std::fs::create_dir(board_projection_path(&store)).unwrap();
    let mut journal = BoardJournal::new();
    let ws_lock = store.lock_ws(Deadline::Never, None).unwrap();
    append_board_events_locked(
        &ws_lock,
        &[b"{\"v\":2,\"id\":\"01950000-0001-7000-8000-000000000001\",\"replica\":\"a1b2c3d4\",\"deps\":[],\"actor\":{\"name\":\"alice\"},\"op\":\"thread_open\",\"target\":\"01950000-0001-7000-8000-000000000001\",\"data\":{\"channel\":\"alpha\",\"body\":\"hi\",\"kind\":\"fyi\"}}\n".to_vec()],
    )
    .unwrap();

    let (proj, cache_err) = load_board_projection_locked_into(&ws_lock, &mut journal).unwrap();
    drop(ws_lock);
    assert_eq!(proj, journal.replay());
    assert_eq!(proj.threads().len(), 1);
    assert!(
        cache_err.is_some(),
        "expected cache save error to be reported"
    );
}

#[test]
fn rekey_staging_avoids_colliding_archive_names_and_refuses_mismatched_destination() {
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
    let kept = b"{\"keep\":1}\n";
    let suff = b"{\"suff\":2}\n";
    let mut full = kept.to_vec();
    full.extend_from_slice(suff);
    std::fs::write(old_dir.join("000001.jsonl"), &full).unwrap();
    // Pre-existing archive with the exact same timestamp must NOT be overwritten or accepted.
    let existing_archive = b"{\"older_fork\":true}\n";
    std::fs::write(
        old_dir.join("000001.jsonl.fork-77-suffix"),
        existing_archive,
    )
    .unwrap();

    let reemitted = b"{\"new\":1}\n".to_vec();
    let quarantine = StagedQuarantineFile {
        source_segment: "000001.jsonl".to_owned(),
        bytes: b"{\"bad\":1}\n".to_vec(),
    };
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
                reemitted_lines: std::slice::from_ref(&reemitted),
                install_old: &[],
                quarantine: std::slice::from_ref(&quarantine),
                truncate_old: &[OldSegmentTruncate {
                    file: "000001.jsonl".to_owned(),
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

    // Inject a mismatched destination segment before recovery: recovery must refuse without
    // deleting either the staged file or the existing destination file.
    let new_dir = store.dir().join(layout::EVENTS).join(new_replica.as_str());
    std::fs::create_dir_all(&new_dir).unwrap();
    let foreign_dst = new_dir.join("000001.jsonl");
    std::fs::write(&foreign_dst, b"{\"unrelated\":9}\n").unwrap();
    let err = store.lock_ws(Deadline::Never, None).unwrap_err();
    assert!(err.to_string().contains("does not match manifest digest"));
    assert_eq!(std::fs::read(&foreign_dst).unwrap(), b"{\"unrelated\":9}\n");
    assert!(
        store
            .dir()
            .join(rekey_stage_dir_name(new_replica))
            .join("segments")
            .join("000001.jsonl")
            .is_file()
    );

    // Once the foreign obstacle is removed, recovery completes and preserves both archives.
    std::fs::remove_file(&foreign_dst).unwrap();
    let _ws_lock = store.lock_ws(Deadline::Never, None).unwrap();
    assert_eq!(
        std::fs::read(old_dir.join("000001.jsonl.fork-77-suffix")).unwrap(),
        existing_archive
    );
    assert_eq!(
        std::fs::read(old_dir.join("000001.jsonl.fork-77-suffix-1")).unwrap(),
        suff
    );
}

#[test]
fn board_append_rejects_fifo_without_blocking() {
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
    let rep_dir = store
        .dir()
        .join(layout::EVENTS)
        .join(binding.replica.as_str());
    std::fs::create_dir_all(&rep_dir).unwrap();
    let fifo_path = rep_dir.join("000001.jsonl");
    assert!(
        std::process::Command::new("mkfifo")
            .arg(&fifo_path)
            .status()
            .unwrap()
            .success()
    );

    // Opening a readerless FIFO must fail immediately (O_NONBLOCK) rather than hanging.
    let ws_lock = store.lock_ws(Deadline::Never, None).unwrap();
    let err = append_board_events_locked(&ws_lock, &[b"{\"k\":1}\n".to_vec()]).unwrap_err();
    assert!(!err.to_string().is_empty());
}
