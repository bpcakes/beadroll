use std::fs::File;
use std::io;
use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::sync::Arc;

use beadroll_core::journal::Journal;
use beadroll_core::json::Object;
use beadroll_core::replay::replay;
use beadroll_test_support::events::{Event, id};
use beadroll_test_support::json;

use super::inspect::{
    AttemptOutcome, SegmentOutcome, inspect_attempt, inspect_attempt_with, inspect_segment,
    inspect_segment_with,
};
use super::*;

#[test]
fn bounded_line_reader_skips_oversized_non_json_lines_and_caps_json_objects() {
    let dir = tempfile::tempdir().unwrap();
    let plain = dir.path().join("plain.jsonl");
    std::fs::write(&plain, "x".repeat(2048)).unwrap();
    assert_eq!(
        inspect_segment(&plain, "0000aa01", 64, None).unwrap().0,
        SegmentOutcome::Unrelated
    );
    assert_eq!(
        inspect_attempt(&plain, "0000aa01", 64, None).unwrap().0,
        AttemptOutcome::Unrelated
    );

    let huge_json = dir.path().join("huge.jsonl");
    std::fs::write(&huge_json, format!("{{\"big\":\"{}\"}}\n", "a".repeat(256))).unwrap();
    assert_eq!(
        inspect_segment(&huge_json, "0000aa01", 64, None).unwrap().0,
        SegmentOutcome::TooLarge
    );
    assert_eq!(
        inspect_attempt(&huge_json, "0000aa01", 64, None).unwrap().0,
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
            inspect_segment(&path, "0000aa01", 4096, None).unwrap().0,
            SegmentOutcome::Unrelated,
            "{label}"
        );
        assert_eq!(
            inspect_attempt(&path, "0000aa01", 4096, None).unwrap().0,
            AttemptOutcome::Unrelated,
            "{label}"
        );
    }
}

#[test]
fn segment_inspection_detects_retained_invalid_placeholders_and_ignores_unrelated_records() {
    let dir = tempfile::tempdir().unwrap();
    let malformed_actor = format!(
        "{{\"v\":1,\"id\":\"{}\",\"replica\":\"0000aa01\",\"deps\":[],\"actor\":123,\
         \"op\":\"create\",\"issue\":null,\"data\":{{}}}}\n",
        id(1)
    );
    let malformed_path = dir.path().join("malformed.jsonl");
    std::fs::write(&malformed_path, &malformed_actor).unwrap();
    assert_eq!(
        inspect_segment(&malformed_path, "0000aa01", 4096, None)
            .unwrap()
            .0,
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

    let non_uuid = dir.path().join("non-uuid.jsonl");
    std::fs::write(&non_uuid, "{\"id\":\"ex-1\",\"title\":\"note\"}\n").unwrap();
    assert_eq!(
        inspect_segment(&non_uuid, "0000aa01", 4096, None)
            .unwrap()
            .0,
        SegmentOutcome::Unrelated
    );

    let foreign = Event::new(&id(2), "init")
        .replica("0000bb02")
        .data(json!({"prefix": "ex"}))
        .json();
    let foreign_path = dir.path().join("foreign.jsonl");
    std::fs::write(&foreign_path, crate::encode_events([&foreign]).unwrap()).unwrap();
    assert_eq!(
        inspect_segment(&foreign_path, "0000aa01", 4096, None)
            .unwrap()
            .0,
        SegmentOutcome::Unrelated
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
        let (outcome, stamp) = inspect_attempt(&path, "0000aa01", 4096, None).unwrap();
        assert_eq!(outcome, AttemptOutcome::Damaged, "{label}");
        assert_eq!(stamp, None, "{label}");
        let mut unrelated = UnrelatedFiles::default();
        let err = check_excluded_attempt(&claims_dir, "0000aa01", &path, &mut unrelated)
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
        inspect_attempt(&malformed, "0000aa01", 4096, None)
            .unwrap()
            .0,
        AttemptOutcome::Damaged
    );

    let combined = claims_dir.join("combined.json");
    std::fs::write(&combined, [first_bytes, second_bytes].concat()).unwrap();
    let (outcome, stamp) = inspect_attempt(&combined, "0000aa01", 4096, None).unwrap();
    assert_eq!(outcome, AttemptOutcome::Candidate);
    assert_eq!(stamp, None);
    let mut unrelated = UnrelatedFiles::default();
    let err = check_excluded_attempt(&claims_dir, "0000aa01", &combined, &mut unrelated)
        .unwrap_err()
        .to_string();
    assert!(err.contains("trusted journal or published commit"), "{err}");
    assert!(err.contains("0600"), "{err}");
    assert!(!err.contains("rename"), "{err}");
}

#[test]
fn negative_inspection_cache_reuses_unchanged_files_and_invalidates_on_change() {
    let dir = tempfile::tempdir().unwrap();
    let notes = dir.path().join("notes.jsonl");
    std::fs::write(&notes, "unrelated log\n").unwrap();

    let mut opens = 0usize;
    let (outcome, stamp) = inspect_segment_with(&notes, "0000aa01", 4096, None, |path| {
        opens += 1;
        File::open(path)
    })
    .unwrap();
    assert_eq!(outcome, SegmentOutcome::Unrelated);
    let stamp = stamp.expect("regular unrelated file yields a cache stamp");
    assert_eq!(opens, 1);

    let (outcome, cached_stamp) =
        inspect_segment_with(&notes, "0000aa01", 4096, Some(stamp), |path| {
            opens += 1;
            File::open(path)
        })
        .unwrap();
    assert_eq!(outcome, SegmentOutcome::Unrelated);
    assert_eq!(cached_stamp, Some(stamp));
    assert_eq!(opens, 1, "unchanged file must not be opened again");

    std::fs::set_permissions(&notes, std::fs::Permissions::from_mode(0o644)).unwrap();
    let (outcome, chmod_stamp) =
        inspect_segment_with(&notes, "0000aa01", 4096, Some(stamp), |path| {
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
        inspect_segment_with(&notes, "0000aa01", 4096, chmod_stamp, |path| {
            opens += 1;
            File::open(path)
        })
        .unwrap();
    assert_eq!(outcome, SegmentOutcome::Events(1));
    assert_eq!(next_stamp, None);
    assert_eq!(opens, 3);

    // Deterministic PermissionDenied on open propagates with the file path even as root.
    let deny = |_: &Path| Err(io::Error::from(io::ErrorKind::PermissionDenied));
    let seg_err = inspect_segment_with(&notes, "0000aa01", 4096, None, deny).unwrap_err();
    assert!(
        matches!(&seg_err, Error::Io(io_err) if io_err.path.as_ref() == Some(&notes)),
        "{seg_err}"
    );
    let att_err = inspect_attempt_with(&notes, "0000aa01", 4096, None, deny).unwrap_err();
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

    assert!(crate::segment_files(&ws).unwrap().is_empty());
    assert_eq!(ws.unrelated_segments.borrow().dir_count(), 2);
    assert!(ws.unrelated_segments.borrow().contains(&dir_a, &stray_a));
    assert!(ws.unrelated_segments.borrow().contains(&dir_b, &stray_b));

    std::fs::remove_file(&stray_a).unwrap();
    assert!(crate::segment_files(&ws).unwrap().is_empty());
    assert_eq!(ws.unrelated_segments.borrow().dir_count(), 1);
    assert!(!ws.unrelated_segments.borrow().contains(&dir_a, &stray_a));
    assert!(ws.unrelated_segments.borrow().contains(&dir_b, &stray_b));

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
    let err = replica_segments(&ws, &folder, "0000aa01")
        .unwrap_err()
        .to_string();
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
    assert!(
        replica_segments(&ws, &folder, "0000aa01")
            .unwrap()
            .is_empty()
    );
    std::fs::remove_file(&dangling).unwrap();

    let looping = folder.join("loop.jsonl");
    symlink(&looping, &looping).unwrap();
    let err = replica_segments(&ws, &folder, "0000aa01").unwrap_err();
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
    let err = check_excluded_attempt(&claims_dir, "0000aa01", &link, &mut unrelated)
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
