use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

use beadroll_core::code::Code;
use beadroll_core::id::ReplicaId;

use beadroll_store::{
    Workspace, active_segment, append_events, check_attempt_target, encode_events, extend_segment,
    pending_dir, repair_tail, segment_files, validated_attempt_path, write_attempt_file,
};
use beadroll_test_support::events::{Event, id, writer_id};
use beadroll_test_support::{Json, json};

use super::{io_failure, refuses_symlink, workspace};

const REPLICA: &str = "0000aa01";

fn rotating(home: &Path, limit: &str) -> Workspace {
    workspace(home, "rotation", &[("BEAD_ROTATE_BYTES", limit)])
}

fn replica_folder(ws: &Workspace) -> (ReplicaId, PathBuf) {
    let replica = writer_id(REPLICA);
    let path = ws.events_dir.join(replica.as_str());
    std::fs::create_dir_all(&path).unwrap();
    (replica, path)
}

fn initial_event() -> Json {
    Event::new(&id(1), "init")
        .replica(REPLICA)
        .data(json!({"prefix": "ex"}))
        .json()
}

fn initial_segment(folder: &Path, name: &str) -> (PathBuf, Vec<u8>) {
    let path = folder.join(name);
    let bytes = encode_events(&[initial_event()]).unwrap();
    std::fs::write(&path, &bytes).unwrap();
    (path, bytes)
}

fn create_event(title: Option<&str>) -> Json {
    let data = match title {
        Some(title) => json!({"key": "ex-1", "fields": {"title": title}}),
        None => json!({"key": "ex-1"}),
    };
    Event::new(&id(2), "create")
        .replica(REPLICA)
        .deps(&[&id(1)])
        .data(data)
        .json()
}

#[track_caller]
fn append_to(ws: &Workspace, path: &Path, mut bytes: Vec<u8>, next: Json) {
    let replica = writer_id(REPLICA);
    assert_eq!(active_segment(ws, replica).unwrap(), path);
    append_events(ws, replica, [&next]).unwrap();
    bytes.extend(encode_events([next]).unwrap());
    assert_eq!(std::fs::read(path).unwrap(), bytes);
}

#[track_caller]
fn refused_rotation(home: &Path, last: i128, expected: &[&str]) -> (PathBuf, Vec<u8>) {
    let ws = rotating(home, "1");
    let (replica, folder) = replica_folder(&ws);
    let (path, bytes) = initial_segment(&folder, &format!("{last}.jsonl"));
    let said = io_failure(append_events(&ws, replica, [create_event(None)]));
    for part in expected {
        assert!(said.contains(part), "{said}");
    }
    assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 1);
    assert_eq!(std::fs::read(&path).unwrap(), bytes);
    (path, bytes)
}

#[test]
fn rotation_accepts_the_last_number_and_refuses_exhaustion_without_writing() {
    let root = tempfile::tempdir().unwrap();
    let ws = rotating(root.path(), "1");
    let (_, folder) = replica_folder(&ws);
    let (path, bytes) = initial_segment(&folder, &format!("{}.jsonl", i128::MAX - 1));
    let target = folder.join(format!("{}.jsonl", i128::MAX));
    append_to(&ws, &target, Vec::new(), create_event(None));
    assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 2);
    assert_eq!(std::fs::read(path).unwrap(), bytes);

    let full = tempfile::tempdir().unwrap();
    refused_rotation(
        full.path(),
        i128::MAX,
        &["is not a numbered journal segment"],
    );
}

#[test]
fn a_rotation_whose_name_would_sort_before_the_last_is_refused_without_writing() {
    let root = tempfile::tempdir().unwrap();
    let (path, bytes) = refused_rotation(
        root.path(),
        999_999,
        &["1000000.jsonl would sort before", "BEAD_ROTATE_BYTES"],
    );
    let roomy = rotating(root.path(), "1000000");
    append_to(&roomy, &path, bytes, create_event(None));
}

#[test]
fn a_bare_jsonl_file_is_never_appended_to() {
    let root = tempfile::tempdir().unwrap();
    let ws = workspace(root.path(), "rotation", &[]);
    let (_, folder) = replica_folder(&ws);
    std::fs::write(folder.join(".jsonl"), b"").unwrap();
    append_to(
        &ws,
        &folder.join("000001.jsonl"),
        Vec::new(),
        initial_event(),
    );
    assert_eq!(std::fs::read(folder.join(".jsonl")).unwrap(), b"");
}

#[test]
fn an_unnumbered_jsonl_file_after_segments_is_never_appended_to() {
    let root = tempfile::tempdir().unwrap();
    let ws = workspace(root.path(), "rotation", &[]);
    let (_, folder) = replica_folder(&ws);
    let (first, initial) = initial_segment(&folder, "000001.jsonl");
    let notes = folder.join("notes.jsonl");
    std::fs::write(&notes, b"stray\n").unwrap();
    let legacy = ws.events_dir.join("arbitrary-name").join("000001.jsonl");
    std::fs::create_dir_all(legacy.parent().unwrap()).unwrap();
    std::fs::write(&legacy, b"legacy\n").unwrap();

    assert_eq!(segment_files(&ws).unwrap(), std::slice::from_ref(&first));
    append_to(&ws, &first, initial, create_event(Some("after")));
    assert_eq!(std::fs::read(&notes).unwrap(), b"stray\n");
    assert_eq!(std::fs::read(&legacy).unwrap(), b"legacy\n");
}

#[test]
fn append_rejects_non_canonical_or_case_conflicting_replica_destinations() {
    let root = tempfile::tempdir().unwrap();
    let ws = workspace(root.path(), "rotation", &[]);
    let init = initial_event();
    for bad in ["a", "0000AA01", "..", "arbitrary-name"] {
        assert!(ReplicaId::parse(bad).is_none());
        let invalid = Event::new(&id(1), "init").replica(bad).json();
        assert_eq!(
            validated_attempt_path(&ws, &[invalid]).unwrap_err().code(),
            Code::Identity
        );
        assert!(!ws.events_dir.join(bad).exists());
    }
    let uppercase = ws.events_dir.join("0000AA01");
    std::fs::create_dir_all(&uppercase).unwrap();
    let error = io_failure(append_events(&ws, writer_id(REPLICA), [&init]));
    assert!(error.contains("0000AA01"), "{error}");
    assert!(!uppercase.join("000001.jsonl").exists());

    std::fs::remove_dir_all(&uppercase).unwrap();
    let folder = ws.events_dir.join(REPLICA);
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("000001.JSONL"), b"stray\n").unwrap();
    let error = io_failure(append_events(&ws, writer_id(REPLICA), [&init]));
    assert!(error.contains("000001.JSONL"), "{error}");
}

#[test]
fn misplaced_events_in_excluded_jsonl_files_fail_closed_with_safe_guidance() {
    let root = tempfile::tempdir().unwrap();
    let ws = workspace(root.path(), "rotation", &[]);
    let (replica, folder) = replica_folder(&ws);
    let init = initial_event();
    append_events(&ws, replica, [&init]).unwrap();

    let created = create_event(Some("trapped"));
    let mut mixed = b"unrelated header\n".to_vec();
    mixed.extend(encode_events([&created]).unwrap());
    for name in ["notes.jsonl", "000002.JSONL", "000001a.jsonl"] {
        let excluded = folder.join(name);
        std::fs::write(&excluded, &mixed).unwrap();
        for text in [
            io_failure(segment_files(&ws)),
            io_failure(active_segment(&ws, replica)),
            io_failure(append_events(&ws, replica, [&created])),
        ] {
            assert!(text.contains(name), "{text}");
            assert!(text.contains("1 journal event"), "{text}");
            assert!(text.contains("published tip"), "{text}");
            assert!(
                text.contains("without altering already-published bytes"),
                "{text}"
            );
            assert!(text.contains("0600"), "{text}");
            assert!(!text.contains("rename"), "{text}");
        }
        std::fs::remove_file(&excluded).unwrap();
    }
}

#[test]
fn unreadable_excluded_jsonl_file_surfaces_io_error() {
    let root = tempfile::tempdir().unwrap();
    let ws = workspace(root.path(), "rotation", &[]);
    let (_, folder) = replica_folder(&ws);
    let blocked = folder.join("notes.jsonl");
    symlink(&blocked, &blocked).unwrap();
    let error = io_failure(segment_files(&ws));
    assert!(error.contains("notes.jsonl"), "{error}");
}

#[test]
fn write_attempt_file_rejects_noncanonical_paths_under_events_while_allowing_pending() {
    let root = tempfile::tempdir().unwrap();
    let ws = workspace(root.path(), "rotation", &[]);
    let claim = [Event::new(&id(1), "claim").replica(REPLICA).json()];
    let rejected = |bad: PathBuf, expected: Code| {
        let error = write_attempt_file(&ws, &bad, &claim).unwrap_err();
        assert_eq!(error.code(), expected, "{}: {error}", bad.display());
        assert!(!bad.exists(), "{} must not be created", bad.display());
    };
    for (rel, expected_code) in [
        ("a/claims/0190-ab.json", Code::Identity),
        ("0000AA01/claims/0190-ab.json", Code::Identity),
        ("0000aa01/other/0190-ab.json", Code::Validation),
        ("0000aa01/claims/UPPER.json", Code::Validation),
        ("0000aa01/claims/sub/0190-ab.json", Code::Validation),
    ] {
        rejected(ws.events_dir.join(rel), expected_code);
    }
    let escaped_dir = root.path().join("outside");
    for bad in [
        ws.events_dir
            .join(&escaped_dir)
            .join("claims")
            .join(format!("{}.json", id(1))),
        escaped_dir.join(format!("{}.json", id(1))),
        ws.dir.join("other").join(format!("{}.json", id(1))),
        pending_dir(&ws).join("sub").join(format!("{}.json", id(1))),
        pending_dir(&ws).join("UPPER.json"),
    ] {
        rejected(bad, Code::Validation);
    }
    let pending = pending_dir(&ws).join(format!("{}.json", id(1)));
    write_attempt_file(&ws, &pending, &claim).unwrap();
    assert!(pending.exists());
}

#[test]
fn validated_attempt_path_checks_raw_fields_before_joining() {
    let root = tempfile::tempdir().unwrap();
    let ws = workspace(root.path(), "rotation", &[]);
    let other_dir = ws.events_dir.join(REPLICA);
    std::fs::create_dir_all(other_dir.join("claims")).unwrap();

    // An absolute replica naming an existing canonical replica folder must be rejected
    // before Path::join discards ws.events_dir.
    let abs_replica = [Event::new(&id(1), "claim")
        .replica(&other_dir.to_string_lossy())
        .json()];
    let err = validated_attempt_path(&ws, &abs_replica).unwrap_err();
    assert_eq!(err.code(), Code::Identity, "{err}");

    let forged_id = other_dir.join("claims").join(id(1));
    let abs_id = [Event::new(&forged_id.to_string_lossy(), "claim")
        .replica("0000bb02")
        .json()];
    let err = validated_attempt_path(&ws, &abs_id).unwrap_err();
    assert_eq!(err.code(), Code::Validation, "{err}");

    let mixed = [
        Event::new(&id(1), "claim").replica(REPLICA).json(),
        Event::new(&id(2), "update").replica("0000bb02").json(),
    ];
    let err = validated_attempt_path(&ws, &mixed).unwrap_err();
    assert_eq!(err.code(), Code::Validation, "{err}");

    let ok = [Event::new(&id(1), "claim").replica(REPLICA).json()];
    assert_eq!(
        validated_attempt_path(&ws, &ok).unwrap().path(),
        other_dir.join("claims").join(format!("{}.json", id(1)))
    );
}

#[test]
fn check_attempt_target_and_writes_reject_symlinked_journal_directories() {
    let root = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let ws = workspace(root.path(), "symlink-preflight", &[]);
    let (replica, machine_dir) = replica_folder(&ws);
    let claims_dir = machine_dir.join("claims");
    let claim_id = id(1);
    let claim = [Event::new(&claim_id, "claim")
        .replica(replica.as_str())
        .json()];
    let confirmed = claims_dir.join(format!("{claim_id}.json"));

    symlink(outside.path(), &claims_dir).unwrap();
    refuses_symlink(check_attempt_target(&ws, &confirmed));
    io_failure(write_attempt_file(&ws, &confirmed, &claim));
    assert!(!outside.path().join(format!("{claim_id}.json")).exists());
    std::fs::remove_file(&claims_dir).unwrap();

    symlink(outside.path().join("dangling"), &claims_dir).unwrap();
    refuses_symlink(check_attempt_target(&ws, &confirmed));
    std::fs::remove_file(&claims_dir).unwrap();

    std::fs::create_dir(&claims_dir).unwrap();
    std::fs::create_dir(&confirmed).unwrap();
    io_failure(check_attempt_target(&ws, &confirmed));
    std::fs::remove_dir(&confirmed).unwrap();
    symlink(outside.path().join("leaf.json"), &confirmed).unwrap();
    io_failure(check_attempt_target(&ws, &confirmed));
    std::fs::remove_file(&confirmed).unwrap();

    std::fs::remove_dir(&claims_dir).unwrap();
    std::fs::remove_dir(&machine_dir).unwrap();
    symlink(outside.path(), &machine_dir).unwrap();
    io_failure(check_attempt_target(&ws, &confirmed));
    io_failure(active_segment(&ws, replica));
    io_failure(append_events(&ws, replica, &claim));
    assert!(!outside.path().join("000001.jsonl").exists());
    std::fs::remove_file(&machine_dir).unwrap();

    std::fs::create_dir(&machine_dir).unwrap();
    let outside_seg = outside.path().join("outside.jsonl");
    std::fs::write(&outside_seg, br#"{"external":1}"#).unwrap();
    let seg_link = machine_dir.join("000001.jsonl");
    symlink(&outside_seg, &seg_link).unwrap();
    io_failure(repair_tail(&ws, &seg_link));
    assert!(
        std::fs::symlink_metadata(&seg_link)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    io_failure(extend_segment(&seg_link, b"more\n"));
    io_failure(append_events(&ws, replica, &claim));
    assert_eq!(std::fs::read(&outside_seg).unwrap(), br#"{"external":1}"#);
    std::fs::remove_file(&seg_link).unwrap();
    std::fs::remove_dir(&machine_dir).unwrap();

    let pending = pending_dir(&ws);
    symlink(outside.path(), &pending).unwrap();
    let pending_file = pending.join(format!("{claim_id}.json"));
    refuses_symlink(check_attempt_target(&ws, &pending_file));
}
