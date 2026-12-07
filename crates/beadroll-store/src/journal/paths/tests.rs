use std::fs::File;
use std::io::{self, BufReader, Read as _, Write as _};
use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use beadroll_core::journal::Journal;
use beadroll_core::json::Object;
use beadroll_core::replay::replay;
use beadroll_test_support::events::{Event, id};
use beadroll_test_support::json;

use super::inspect::{
    AttemptOutcome, FileStamp, SegmentOutcome, inspect_attempt, inspect_attempt_reader,
    inspect_attempt_with, inspect_segment, inspect_segment_reader, inspect_segment_with,
    open_nonblocking,
};
use super::*;

#[test]
fn bounded_line_reader_skips_oversized_non_json_lines_and_caps_json_objects() {
    let dir = tempfile::tempdir().unwrap();
    let plain = dir.path().join("plain.jsonl");
    std::fs::write(&plain, "x".repeat(2048)).unwrap();
    assert_eq!(
        inspect_segment(&plain, 64, None, 0).unwrap().0,
        SegmentOutcome::Unrelated
    );
    assert_eq!(
        inspect_attempt(&plain, 64, None, 0).unwrap().0,
        AttemptOutcome::Unrelated
    );

    let huge_json = dir.path().join("huge.jsonl");
    std::fs::write(&huge_json, format!("{{\"big\":\"{}\"}}\n", "a".repeat(256))).unwrap();
    assert_eq!(
        inspect_segment(&huge_json, 64, None, 0).unwrap().0,
        SegmentOutcome::TooLarge
    );
    assert_eq!(
        inspect_attempt(&huge_json, 64, None, 0).unwrap().0,
        AttemptOutcome::TooLarge
    );
}

#[test]
fn non_json_whitespace_around_records_is_rejected_as_replay_rejects_it() {
    let dir = tempfile::tempdir().unwrap();
    let ev = Event::new(&id(1), "claim")
        .replica("0000aa01")
        .data(json!({"mode": "offline", "generation": 1}))
        .json();
    let line = crate::encode_events([&ev]).unwrap();
    for (label, wrapped) in [
        ("leading-ff", [b"\x0c".as_slice(), &line].concat()),
        ("leading-vt", [b"\x0b".as_slice(), &line].concat()),
        (
            "trailing-ff",
            [line.strip_suffix(b"\n").unwrap(), b"\x0c\n"].concat(),
        ),
        (
            "trailing-vt",
            [line.strip_suffix(b"\n").unwrap(), b"\x0b\n"].concat(),
        ),
    ] {
        let path = dir.path().join(format!("{label}.jsonl"));
        std::fs::write(&path, &wrapped).unwrap();
        assert_eq!(
            inspect_segment(&path, 4096, None, 0).unwrap().0,
            SegmentOutcome::Unrelated,
            "{label}"
        );
        assert_eq!(
            inspect_attempt(&path, 4096, None, 0).unwrap().0,
            AttemptOutcome::Unrelated,
            "{label}"
        );
    }
}

#[test]
fn segment_and_attempt_inspection_surface_placeholders_and_foreign_quarantine_conflicts() {
    let dir = tempfile::tempdir().unwrap();
    let malformed_actor = format!(
        "{{\"v\":1,\"id\":\"{}\",\"replica\":\"0000aa01\",\"deps\":[],\"actor\":123,\
         \"op\":\"create\",\"issue\":null,\"data\":{{}}}}\n",
        id(1)
    );
    let malformed_path = dir.path().join("malformed.jsonl");
    std::fs::write(&malformed_path, &malformed_actor).unwrap();
    assert_eq!(
        inspect_segment(&malformed_path, 4096, None, 0).unwrap().0,
        SegmentOutcome::Events(1)
    );

    // Confirm replay retains that ID as a dependency target so dependents do not wait.
    let dependent = Event::new(&id(2), "init")
        .replica("0000aa01")
        .deps(&[&id(1)])
        .data(json!({"prefix": "ex"}))
        .json();
    let dep_bytes = crate::encode_events([&dependent]).unwrap();
    let mut with_placeholder = Journal::new();
    with_placeholder.add_segment(malformed_actor.as_bytes(), "0000aa01", "malformed.jsonl");
    with_placeholder.add_segment(&dep_bytes, "0000aa01", "000001.jsonl");
    let state = replay(with_placeholder).unwrap();
    assert!(state.pending().is_empty());
    assert!(state.prefix().is_some());

    let mut without_placeholder = Journal::new();
    without_placeholder.add_segment(&dep_bytes, "0000aa01", "000001.jsonl");
    let state = replay(without_placeholder).unwrap();
    assert_eq!(state.pending().len(), 1);
    assert!(state.prefix().is_none());

    // Non-UUID JSON stays ignored.
    let non_uuid = dir.path().join("non-uuid.jsonl");
    std::fs::write(&non_uuid, "{\"id\":\"ex-1\",\"title\":\"note\"}\n").unwrap();
    assert_eq!(
        inspect_segment(&non_uuid, 4096, None, 0).unwrap().0,
        SegmentOutcome::Unrelated
    );

    // A conflicting foreign-replica record quarantined the canonical copy during replay,
    // so excluded segments and claim files holding foreign records must also be surfaced.
    let canonical = Event::new(&id(3), "init")
        .replica("0000bb02")
        .data(json!({"prefix": "ex"}))
        .json();
    let conflicting = Event::new(&id(3), "init")
        .replica("0000bb02")
        .data(json!({"prefix": "other"}))
        .json();
    let canonical_bytes = crate::encode_events([&canonical]).unwrap();
    let conflicting_bytes = crate::encode_events([&conflicting]).unwrap();
    let mut quarantined = Journal::new();
    quarantined.add_segment(&canonical_bytes, "0000bb02", "000001.jsonl");
    quarantined.add_segment(&conflicting_bytes, "0000aa01", "notes.jsonl");
    assert!(replay(quarantined).unwrap().prefix().is_none());

    let foreign_seg = dir.path().join("foreign.jsonl");
    std::fs::write(&foreign_seg, &conflicting_bytes).unwrap();
    assert_eq!(
        inspect_segment(&foreign_seg, 4096, None, 0).unwrap().0,
        SegmentOutcome::Events(1)
    );

    let foreign_claim = Event::new(&id(4), "claim")
        .replica("0000bb02")
        .data(json!({"mode": "offline", "generation": 1}))
        .json();
    let foreign_att = dir.path().join("foreign.json");
    std::fs::write(
        &foreign_att,
        crate::encode_events([&foreign_claim]).unwrap(),
    )
    .unwrap();
    assert_eq!(
        inspect_attempt(&foreign_att, 4096, None, 0).unwrap().0,
        AttemptOutcome::Candidate
    );
}

#[test]
fn damaged_and_multi_event_misplaced_attempts_fail_closed_without_caching_as_unrelated() {
    let dir = tempfile::tempdir().unwrap();
    let claims_dir = dir.path().join("claims");
    std::fs::create_dir_all(&claims_dir).unwrap();
    let first = Event::new(&id(1), "claim")
        .replica("0000aa01")
        .data(json!({"mode": "offline", "generation": 1}))
        .json();
    let second = Event::new(&id(2), "claim")
        .replica("0000aa01")
        .data(json!({"mode": "offline", "generation": 2}))
        .json();
    let first_bytes = crate::encode_events([&first]).unwrap();
    let second_bytes = crate::encode_events([&second]).unwrap();

    for (label, bytes) in [
        (
            "tail-truncated.json",
            [first_bytes.as_slice(), b"{\"v\":1,\"id\":\"0190"].concat(),
        ),
        (
            "head-truncated.json",
            [
                b"{\"v\":1,\"id\":\"0190\n".as_slice(),
                first_bytes.as_slice(),
            ]
            .concat(),
        ),
    ] {
        let path = claims_dir.join(label);
        std::fs::write(&path, &bytes).unwrap();
        let (outcome, stamp) = inspect_attempt(&path, 4096, None, 0).unwrap();
        assert_eq!(outcome, AttemptOutcome::Damaged, "{label}");
        assert_eq!(stamp, None, "{label}");
        let mut unrelated = UnrelatedFiles::default();
        let err = check_excluded_attempt(&claims_dir, "0000aa01", &path, 0, &mut unrelated)
            .unwrap_err()
            .to_string();
        assert!(err.contains("damaged or incomplete"), "{label}: {err}");
        assert!(err.contains("0600"), "{label}: {err}");
        assert!(!err.contains("rename"), "{label}: {err}");
        assert!(!unrelated.contains(&claims_dir, &path), "{label}");
    }

    let malformed = claims_dir.join("malformed-actor.json");
    std::fs::write(
        &malformed,
        format!(
            "{{\"v\":1,\"id\":\"{}\",\"replica\":\"0000aa01\",\"deps\":[],\"actor\":123,\
             \"op\":\"claim\",\"issue\":\"ex-1\",\"data\":{{\"mode\":\"offline\",\"generation\":1}}}}\n",
            id(3)
        ),
    )
    .unwrap();
    assert_eq!(
        inspect_attempt(&malformed, 4096, None, 0).unwrap().0,
        AttemptOutcome::Damaged
    );

    let combined = claims_dir.join("combined.json");
    std::fs::write(&combined, [first_bytes, second_bytes].concat()).unwrap();
    let (outcome, stamp) = inspect_attempt(&combined, 4096, None, 0).unwrap();
    assert_eq!(outcome, AttemptOutcome::Candidate);
    assert_eq!(stamp, None);
    let mut unrelated = UnrelatedFiles::default();
    let err = check_excluded_attempt(&claims_dir, "0000aa01", &combined, 0, &mut unrelated)
        .unwrap_err()
        .to_string();
    assert!(err.contains("trusted journal or published commit"), "{err}");
    assert!(err.contains("0600"), "{err}");
    assert!(!err.contains("rename"), "{err}");
}

#[test]
fn inspection_bounds_reads_to_open_size_and_does_not_cache_growing_or_unsettled_files() {
    let dir = tempfile::tempdir().unwrap();
    let growing = dir.path().join("growing.jsonl");
    std::fs::write(&growing, "short\n").unwrap();
    let initial_len = std::fs::metadata(&growing).unwrap().len();

    // Appending after the open-size bound must not keep the reader running past `initial_len`.
    let reader_file = File::open(&growing).unwrap();
    let mut appender = std::fs::OpenOptions::new()
        .append(true)
        .open(&growing)
        .unwrap();
    let ev = Event::new(&id(1), "init")
        .replica("0000aa01")
        .data(json!({"prefix": "ex"}))
        .json();
    appender
        .write_all(&crate::encode_events([&ev]).unwrap())
        .unwrap();
    let mut seg_reader = BufReader::new(reader_file.take(initial_len));
    assert_eq!(
        inspect_segment_reader(&mut seg_reader, &growing, 4096).unwrap(),
        SegmentOutcome::Unrelated
    );
    let mut att_reader = BufReader::new(File::open(&growing).unwrap().take(initial_len));
    assert_eq!(
        inspect_attempt_reader(&mut att_reader, &growing, 4096).unwrap(),
        AttemptOutcome::Unrelated
    );

    // An unsettled file (within the coarse-clock margin) is never cached so a same-tick
    // same-length rewrite cannot be hidden.
    let fresh = dir.path().join("fresh.jsonl");
    std::fs::write(&fresh, "unrelated\n").unwrap();
    let fresh_stamp = FileStamp::of_meta(&std::fs::metadata(&fresh).unwrap()).unwrap();
    let mut opens = 0usize;
    let (outcome, cached) =
        inspect_segment_with(&fresh, 4096, None, fresh_stamp.written(), |path| {
            opens += 1;
            File::open(path)
        })
        .unwrap();
    assert_eq!(outcome, SegmentOutcome::Unrelated);
    assert_eq!(cached, None, "unsettled file must not be cached");
    assert_eq!(opens, 1);

    let (outcome, _) = inspect_segment_with(
        &fresh,
        4096,
        Some(fresh_stamp),
        fresh_stamp.written(),
        |path| {
            opens += 1;
            File::open(path)
        },
    )
    .unwrap();
    assert_eq!(outcome, SegmentOutcome::Unrelated);
    assert_eq!(opens, 2, "unsettled cached stamp must trigger reinspection");
}

#[test]
fn negative_inspection_cache_reuses_settled_files_and_invalidates_on_change() {
    let dir = tempfile::tempdir().unwrap();
    let notes = dir.path().join("notes.jsonl");
    std::fs::write(&notes, "unrelated log\n").unwrap();
    std::fs::set_permissions(&notes, std::fs::Permissions::from_mode(0o600)).unwrap();
    crate::testing::set_modified(&notes, SystemTime::now() - Duration::from_secs(60));
    let settled = FileStamp::of_meta(&std::fs::metadata(&notes).unwrap())
        .unwrap()
        .written()
        + 120_000_000_000;

    let mut opens = 0usize;
    let (outcome, stamp) = inspect_segment_with(&notes, 4096, None, settled, |path| {
        opens += 1;
        File::open(path)
    })
    .unwrap();
    assert_eq!(outcome, SegmentOutcome::Unrelated);
    let stamp = stamp.expect("settled regular unrelated file yields a cache stamp");
    assert_eq!(opens, 1);

    let (outcome, cached_stamp) =
        inspect_segment_with(&notes, 4096, Some(stamp), settled, |path| {
            opens += 1;
            File::open(path)
        })
        .unwrap();
    assert_eq!(outcome, SegmentOutcome::Unrelated);
    assert_eq!(cached_stamp, Some(stamp));
    assert_eq!(opens, 1, "unchanged settled file must not be opened again");

    std::fs::set_permissions(&notes, std::fs::Permissions::from_mode(0o644)).unwrap();
    let after_chmod_settled = FileStamp::of_meta(&std::fs::metadata(&notes).unwrap())
        .unwrap()
        .written()
        + 120_000_000_000;
    let (outcome, chmod_stamp) =
        inspect_segment_with(&notes, 4096, Some(stamp), after_chmod_settled, |path| {
            opens += 1;
            File::open(path)
        })
        .unwrap();
    assert_eq!(outcome, SegmentOutcome::Unrelated);
    assert_eq!(opens, 2);
    assert_ne!(chmod_stamp, Some(stamp));

    let ev = Event::new(&id(1), "init")
        .replica("0000aa01")
        .data(json!({"prefix": "ex"}))
        .json();
    std::fs::write(&notes, crate::encode_events([&ev]).unwrap()).unwrap();
    let (outcome, next_stamp) =
        inspect_segment_with(&notes, 4096, chmod_stamp, after_chmod_settled, |path| {
            opens += 1;
            File::open(path)
        })
        .unwrap();
    assert_eq!(outcome, SegmentOutcome::Events(1));
    assert_eq!(next_stamp, None);
    assert_eq!(opens, 3);

    // Deterministic PermissionDenied on open propagates with the file path even as root.
    let deny = |_: &Path| Err(io::Error::from(io::ErrorKind::PermissionDenied));
    let seg_err = inspect_segment_with(&notes, 4096, None, settled, deny).unwrap_err();
    assert!(
        matches!(&seg_err, Error::Io(io_err) if io_err.path.as_ref() == Some(&notes)),
        "{seg_err}"
    );
    let att_err = inspect_attempt_with(&notes, 4096, None, settled, deny).unwrap_err();
    assert!(
        matches!(&att_err, Error::Io(io_err) if io_err.path.as_ref() == Some(&notes)),
        "{att_err}"
    );
}

#[test]
fn unrelated_file_cache_prunes_per_directory_and_drops_removed_replica_folders() {
    let home = tempfile::tempdir().unwrap();
    let settings = Arc::new(crate::Settings::at_home(home.path(), None));
    let ws = Workspace::new(settings, "cache-ws", None, None, Object::new()).unwrap();
    let dir_a = ws.events_dir.join("0000aa01");
    let dir_b = ws.events_dir.join("0000bb02");
    std::fs::create_dir_all(&dir_a).unwrap();
    std::fs::create_dir_all(&dir_b).unwrap();
    let stray_a = dir_a.join("stray.jsonl");
    let stray_b = dir_b.join("stray.jsonl");
    std::fs::write(&stray_a, "not events\n").unwrap();
    std::fs::write(&stray_b, "not events\n").unwrap();
    let stamp_a = FileStamp::of_meta(&std::fs::metadata(&stray_a).unwrap()).unwrap();
    let stamp_b = FileStamp::of_meta(&std::fs::metadata(&stray_b).unwrap()).unwrap();
    ws.unrelated_segments
        .borrow_mut()
        .update(&dir_a, &stray_a, None, Some(stamp_a));
    ws.unrelated_segments
        .borrow_mut()
        .update(&dir_b, &stray_b, None, Some(stamp_b));
    assert_eq!(ws.unrelated_segments.borrow().dir_count(), 2);

    std::fs::remove_file(&stray_a).unwrap();
    assert!(crate::segment_files(&ws).unwrap().is_empty());
    assert!(!ws.unrelated_segments.borrow().contains(&dir_a, &stray_a));

    std::fs::remove_dir_all(&dir_b).unwrap();
    assert!(crate::segment_files(&ws).unwrap().is_empty());
    assert_eq!(ws.unrelated_segments.borrow().dir_count(), 0);
}

#[test]
fn symlinked_excluded_files_are_surfaced_without_caching_or_renaming() {
    let home = tempfile::tempdir().unwrap();
    let settings = Arc::new(crate::Settings::at_home(home.path(), None));
    let ws = Workspace::new(settings, "symlink-ws", None, None, Object::new()).unwrap();
    let folder = ws.events_dir.join("0000aa01");
    let claims_dir = folder.join("claims");
    std::fs::create_dir_all(&claims_dir).unwrap();

    let backup_dir = tempfile::tempdir().unwrap();
    let seg_event = Event::new(&id(1), "init")
        .replica("0000aa01")
        .data(json!({"prefix": "ex"}))
        .json();
    let backup_seg = backup_dir.path().join("backup-seg.jsonl");
    std::fs::write(&backup_seg, crate::encode_events([&seg_event]).unwrap()).unwrap();

    let seg_link = folder.join("notes.jsonl");
    symlink(&backup_seg, &seg_link).unwrap();
    let err = replica_segments(&ws, &folder).unwrap_err().to_string();
    assert!(err.contains("notes.jsonl"), "{err}");
    assert!(
        err.contains("without modifying any symlink target"),
        "{err}"
    );
    assert!(err.contains("0600"), "{err}");
    assert!(!err.contains("rename"), "{err}");
    std::fs::remove_file(&seg_link).unwrap();

    // Dangling symlink is skipped; symlink loop surfaces an IO error unconditionally.
    let dangling = folder.join("dangling.jsonl");
    symlink(backup_dir.path().join("missing.jsonl"), &dangling).unwrap();
    assert!(replica_segments(&ws, &folder).unwrap().is_empty());
    std::fs::remove_file(&dangling).unwrap();

    let looping = folder.join("loop.jsonl");
    symlink(&looping, &looping).unwrap();
    let err = replica_segments(&ws, &folder).unwrap_err();
    assert_eq!(err.code().as_str(), "IO");
    assert!(err.to_string().contains("loop.jsonl"), "{err}");
    std::fs::remove_file(&looping).unwrap();

    let claim_id = id(2);
    let att_event = Event::new(&claim_id, "claim")
        .replica("0000aa01")
        .data(json!({"mode": "offline", "generation": 1}))
        .json();
    let backup_att = backup_dir.path().join("backup-att.json");
    std::fs::write(&backup_att, crate::encode_events([&att_event]).unwrap()).unwrap();

    let mut unrelated = UnrelatedFiles::default();
    let link = claims_dir.join("restored.json");
    symlink(&backup_att, &link).unwrap();
    let err = check_excluded_attempt(&claims_dir, "0000aa01", &link, 0, &mut unrelated)
        .unwrap_err()
        .to_string();
    assert!(err.contains("restored.json"), "{err}");
    assert!(
        err.contains("without modifying any symlink target"),
        "{err}"
    );
    assert!(err.contains("0600"), "{err}");
    assert!(!err.contains("rename"), "{err}");
}

#[test]
fn excluded_file_swapped_for_fifo_before_open_does_not_block() {
    let dir = tempfile::tempdir().unwrap();
    let swap_to_fifo = |path: &Path| {
        std::fs::remove_file(path).unwrap();
        let status = Command::new("mkfifo").arg(path).status().unwrap();
        assert!(status.success(), "mkfifo failed for {}", path.display());
        open_nonblocking(path)
    };

    let seg = dir.path().join("notes.jsonl");
    std::fs::write(&seg, "not json\n").unwrap();
    let (outcome, stamp) = inspect_segment_with(&seg, 1024, None, 0, swap_to_fifo).unwrap();
    assert_eq!(outcome, SegmentOutcome::Unrelated);
    assert_eq!(stamp, None);

    let att = dir.path().join("restored.json");
    std::fs::write(&att, "not json\n").unwrap();
    let (outcome, stamp) = inspect_attempt_with(&att, 1024, None, 0, swap_to_fifo).unwrap();
    assert_eq!(outcome, AttemptOutcome::Unrelated);
    assert_eq!(stamp, None);

    let target = dir.path().join("target.jsonl");
    std::fs::write(&target, "not json\n").unwrap();
    let link = dir.path().join("linked.jsonl");
    symlink(&target, &link).unwrap();
    let (outcome, stamp) = inspect_segment_with(&link, 1024, None, 0, |path| {
        std::fs::remove_file(&target).unwrap();
        let status = Command::new("mkfifo").arg(&target).status().unwrap();
        assert!(status.success(), "mkfifo failed for {}", target.display());
        open_nonblocking(path)
    })
    .unwrap();
    assert_eq!(outcome, SegmentOutcome::Unrelated);
    assert_eq!(stamp, None);
}
