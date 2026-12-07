use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::sync::Arc;

use beadroll_core::journal::Journal;
use beadroll_core::json::Object;
use beadroll_core::replay::replay;
use beadroll_test_support::events::{Event, id};
use beadroll_test_support::json;

use super::inspect::{
    AttemptOutcome, SegmentOutcome, SourceKind, inspect_attempt_with, inspect_segment_with,
};
use super::*;

#[test]
fn bounded_line_reader_skips_oversized_non_json_lines_and_caps_json_objects() {
    let dir = tempfile::tempdir().unwrap();
    let plain = dir.path().join("plain.jsonl");
    std::fs::write(&plain, "x".repeat(2048)).unwrap();
    assert_eq!(
        inspect_segment_with(&plain, "0000aa01", 64, None, || {})
            .unwrap()
            .0,
        SegmentOutcome::Unrelated
    );
    assert_eq!(
        inspect_attempt_with(&plain, "0000aa01", 64, None, || {})
            .unwrap()
            .0,
        AttemptOutcome::Unrelated
    );

    let huge_json = dir.path().join("huge.jsonl");
    std::fs::write(&huge_json, format!("{{\"big\":\"{}\"}}\n", "a".repeat(256))).unwrap();
    assert_eq!(
        inspect_segment_with(&huge_json, "0000aa01", 64, None, || {})
            .unwrap()
            .0,
        SegmentOutcome::TooLarge {
            kind: SourceKind::RegularFile
        }
    );
    assert_eq!(
        inspect_attempt_with(&huge_json, "0000aa01", 64, None, || {})
            .unwrap()
            .0,
        AttemptOutcome::TooLarge {
            kind: SourceKind::RegularFile
        }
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
            inspect_segment_with(&path, "0000aa01", 4096, None, || {})
                .unwrap()
                .0,
            SegmentOutcome::Unrelated,
            "{label}"
        );
        assert_eq!(
            inspect_attempt_with(&path, "0000aa01", 4096, None, || {})
                .unwrap()
                .0,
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
        inspect_segment_with(&malformed_path, "0000aa01", 4096, None, || {})
            .unwrap()
            .0,
        SegmentOutcome::Events {
            count: 1,
            kind: SourceKind::RegularFile
        }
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
        inspect_segment_with(&non_uuid, "0000aa01", 4096, None, || {})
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
        inspect_segment_with(&foreign_path, "0000aa01", 4096, None, || {})
            .unwrap()
            .0,
        SegmentOutcome::Unrelated
    );
}

#[test]
fn negative_inspection_cache_reuses_unchanged_files_and_invalidates_on_change() {
    let dir = tempfile::tempdir().unwrap();
    let notes = dir.path().join("notes.jsonl");
    std::fs::write(&notes, "unrelated log\n").unwrap();

    let mut opens = 0usize;
    let (outcome, stamp) =
        inspect_segment_with(&notes, "0000aa01", 4096, None, || opens += 1).unwrap();
    assert_eq!(outcome, SegmentOutcome::Unrelated);
    let stamp = stamp.expect("regular unrelated file yields a cache stamp");
    assert_eq!(opens, 1);

    let (outcome, cached_stamp) =
        inspect_segment_with(&notes, "0000aa01", 4096, Some(stamp), || opens += 1).unwrap();
    assert_eq!(outcome, SegmentOutcome::Unrelated);
    assert_eq!(cached_stamp, Some(stamp));
    assert_eq!(opens, 1, "unchanged file must not be opened again");

    // Mode change alone invalidates the cached stamp even when content is unchanged.
    std::fs::set_permissions(&notes, std::fs::Permissions::from_mode(0o644)).unwrap();
    let (outcome, chmod_stamp) =
        inspect_segment_with(&notes, "0000aa01", 4096, Some(stamp), || opens += 1).unwrap();
    assert_eq!(outcome, SegmentOutcome::Unrelated);
    assert_eq!(opens, 2);
    assert_ne!(chmod_stamp, Some(stamp));

    // Content change invalidates the cached stamp and surfaces the new event.
    let ev = Event::new(&id(1), "init")
        .replica("0000aa01")
        .data(json!({"prefix": "ex"}))
        .json();
    std::fs::write(&notes, crate::encode_events([&ev]).unwrap()).unwrap();
    let (outcome, next_stamp) =
        inspect_segment_with(&notes, "0000aa01", 4096, chmod_stamp, || opens += 1).unwrap();
    assert_eq!(
        outcome,
        SegmentOutcome::Events {
            count: 1,
            kind: SourceKind::RegularFile
        }
    );
    assert_eq!(next_stamp, None);
    assert_eq!(opens, 3);

    // Attempt cache obeys the same skip-on-hit and invalidate-on-change rules.
    let attempt_note = dir.path().join("notes.json");
    std::fs::write(&attempt_note, "{\"note\":1}\n").unwrap();
    let mut attempt_opens = 0usize;
    let (outcome, att_stamp) =
        inspect_attempt_with(&attempt_note, "0000aa01", 4096, None, || attempt_opens += 1).unwrap();
    assert_eq!(outcome, AttemptOutcome::Unrelated);
    assert_eq!(attempt_opens, 1);
    let (outcome, _) = inspect_attempt_with(&attempt_note, "0000aa01", 4096, att_stamp, || {
        attempt_opens += 1;
    })
    .unwrap();
    assert_eq!(outcome, AttemptOutcome::Unrelated);
    assert_eq!(attempt_opens, 1);

    // Workspace cache caches unrelated segments and prunes them when deleted.
    let home = tempfile::tempdir().unwrap();
    let settings = Arc::new(crate::Settings::at_home(home.path(), None));
    let ws = Workspace::new(settings, "cache-ws", None, None, Object::new()).unwrap();
    let folder = ws.events_dir.join("0000aa01");
    std::fs::create_dir_all(&folder).unwrap();
    let stray = folder.join("stray.jsonl");
    std::fs::write(&stray, "not events\n").unwrap();
    assert!(
        replica_segments(&ws, &folder, "0000aa01")
            .unwrap()
            .is_empty()
    );
    assert!(ws.unrelated_segments.borrow().contains_key(&stray));
    std::fs::remove_file(&stray).unwrap();
    assert!(
        replica_segments(&ws, &folder, "0000aa01")
            .unwrap()
            .is_empty()
    );
    assert!(!ws.unrelated_segments.borrow().contains_key(&stray));
}

#[test]
fn symlinked_misplaced_files_advise_copying_into_private_regular_files() {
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

    // Symlinked fresh segment must never recommend renaming the symlink.
    let seg_link = folder.join("notes.jsonl");
    symlink(&backup_seg, &seg_link).unwrap();
    let err = replica_segments(&ws, &folder, "0000aa01")
        .unwrap_err()
        .to_string();
    assert!(err.contains("symlink"), "{err}");
    assert!(err.contains("private (0600) regular file"), "{err}");
    assert!(err.contains("000001.jsonl"), "{err}");
    assert!(!err.contains("rename"), "{err}");
    std::fs::remove_file(&seg_link).unwrap();

    // Symlinked case-misnamed segment must advise copying into a private regular file.
    let upper_link = folder.join("000001.JSONL");
    symlink(&backup_seg, &upper_link).unwrap();
    let err = replica_segments(&ws, &folder, "0000aa01")
        .unwrap_err()
        .to_string();
    assert!(err.contains("symlink"), "{err}");
    assert!(err.contains("private (0600) regular file"), "{err}");
    assert!(err.contains("000001.jsonl"), "{err}");
    assert!(!err.contains("rename"), "{err}");
    std::fs::remove_file(&upper_link).unwrap();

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

    // Symlinked attempt (fresh and case-only) never recommends renaming the symlink.
    let claim_id = id(2);
    let att_event = Event::new(&claim_id, "claim")
        .replica("0000aa01")
        .data(json!({"mode": "offline", "generation": 1}))
        .json();
    let backup_att = backup_dir.path().join("backup-att.json");
    std::fs::write(&backup_att, crate::encode_events([&att_event]).unwrap()).unwrap();

    let mut unrelated = HashMap::new();
    for name in [
        "restored.json".to_owned(),
        format!("{}.json", claim_id.to_ascii_uppercase()),
    ] {
        let link = claims_dir.join(&name);
        symlink(&backup_att, &link).unwrap();
        let err = check_excluded_attempt(
            &claims_dir,
            "0000aa01",
            &link,
            std::slice::from_ref(&link),
            &mut unrelated,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("symlink"), "{name}: {err}");
        assert!(err.contains("private (0600) regular file"), "{name}: {err}");
        assert!(err.contains(&format!("{claim_id}.json")), "{name}: {err}");
        assert!(!err.contains("rename"), "{name}: {err}");
        std::fs::remove_file(&link).unwrap();
    }
}
