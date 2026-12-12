use std::os::unix::fs::symlink;

use beadroll_store::{
    Configuration, Workspace, active_segment, append_events, check_attempt_target, encode_events,
    extend_segment, pending_dir, repair_tail, segment_files, validated_attempt_path,
    write_attempt_file,
};
use beadroll_test_support::events::{Event, id, writer_id};
use beadroll_test_support::json;

#[test]
fn rotation_accepts_the_last_number_and_refuses_exhaustion_without_writing() {
    for last in [i128::MAX - 1, i128::MAX] {
        let root = tempfile::tempdir().unwrap();
        let ws = Workspace::new(
            crate::settings(root.path(), &[("BEAD_ROTATE_BYTES", "1")]),
            "rotation",
            None,
            None,
            Configuration::default(),
        )
        .unwrap();
        let replica = writer_id("0000aa01");
        let folder = ws.events_dir.join(replica.as_str());
        std::fs::create_dir_all(&folder).unwrap();
        let original = Event::new(&id(1), "init")
            .replica(replica.as_str())
            .data(json!({"prefix": "ex"}))
            .json();
        let bytes = encode_events(&[original]).unwrap();
        let path = folder.join(format!("{last}.jsonl"));
        std::fs::write(&path, &bytes).unwrap();
        let next = Event::new(&id(2), "create")
            .replica(replica.as_str())
            .deps(&[&id(1)])
            .data(json!({"key": "ex-1"}))
            .json();
        if last == i128::MAX {
            let error = append_events(&ws, replica, [&next]).unwrap_err();
            assert_eq!(error.code().as_str(), "IO");
            assert!(
                error
                    .to_string()
                    .contains("is not a numbered journal segment")
            );
            assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 1);
        } else {
            let target = folder.join(format!("{}.jsonl", i128::MAX));
            assert_eq!(active_segment(&ws, replica).unwrap(), target);
            append_events(&ws, replica, [&next]).unwrap();
            assert_eq!(
                std::fs::read(target).unwrap(),
                encode_events(&[next]).unwrap()
            );
            assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 2);
        }
        assert_eq!(std::fs::read(path).unwrap(), bytes);
    }
}

#[test]
fn a_rotation_whose_name_would_sort_before_the_last_is_refused_without_writing() {
    let root = tempfile::tempdir().unwrap();
    let settings = |rotate: &str| {
        Workspace::new(
            crate::settings(root.path(), &[("BEAD_ROTATE_BYTES", rotate)]),
            "rotation",
            None,
            None,
            Configuration::default(),
        )
        .unwrap()
    };
    let ws = settings("1");
    let replica = writer_id("0000aa01");
    let folder = ws.events_dir.join(replica.as_str());
    std::fs::create_dir_all(&folder).unwrap();
    let original = Event::new(&id(1), "init")
        .replica(replica.as_str())
        .data(json!({"prefix": "ex"}))
        .json();
    let bytes = encode_events(&[original]).unwrap();
    let path = folder.join("999999.jsonl");
    std::fs::write(&path, &bytes).unwrap();
    let next = Event::new(&id(2), "create")
        .replica(replica.as_str())
        .deps(&[&id(1)])
        .data(json!({"key": "ex-1"}))
        .json();
    let error = append_events(&ws, replica, [&next]).unwrap_err();
    assert_eq!(error.code().as_str(), "IO");
    let said = error.to_string();
    assert!(said.contains("1000000.jsonl would sort before"), "{said}");
    assert!(said.contains("BEAD_ROTATE_BYTES"), "{said}");
    assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 1);
    assert_eq!(std::fs::read(&path).unwrap(), bytes);
    let roomy = settings("1000000");
    assert_eq!(active_segment(&roomy, replica).unwrap(), path);
    append_events(&roomy, replica, [&next]).unwrap();
    let mut both = bytes;
    both.extend(encode_events(&[next]).unwrap());
    assert_eq!(std::fs::read(&path).unwrap(), both);
}

#[test]
fn a_bare_jsonl_file_is_never_appended_to() {
    let root = tempfile::tempdir().unwrap();
    let ws = Workspace::new(
        crate::settings(root.path(), &[]),
        "rotation",
        None,
        None,
        Configuration::default(),
    )
    .unwrap();
    let replica = writer_id("0000aa01");
    let folder = ws.events_dir.join(replica.as_str());
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join(".jsonl"), b"").unwrap();
    let first = folder.join("000001.jsonl");
    assert_eq!(active_segment(&ws, replica).unwrap(), first);
    let init = Event::new(&id(1), "init")
        .replica(replica.as_str())
        .data(json!({"prefix": "ex"}))
        .json();
    append_events(&ws, replica, [&init]).unwrap();
    assert_eq!(
        std::fs::read(&first).unwrap(),
        encode_events(&[init]).unwrap()
    );
    assert_eq!(std::fs::read(folder.join(".jsonl")).unwrap(), b"");
}

#[test]
fn an_unnumbered_jsonl_file_after_segments_is_never_appended_to() {
    let root = tempfile::tempdir().unwrap();
    let ws = Workspace::new(
        crate::settings(root.path(), &[]),
        "rotation",
        None,
        None,
        Configuration::default(),
    )
    .unwrap();
    let replica = writer_id("0000aa01");
    let folder = ws.events_dir.join(replica.as_str());
    std::fs::create_dir_all(&folder).unwrap();
    let first = folder.join("000001.jsonl");
    let init = Event::new(&id(1), "init")
        .replica(replica.as_str())
        .data(json!({"prefix": "ex"}))
        .json();
    let initial = encode_events(&[init]).unwrap();
    std::fs::write(&first, &initial).unwrap();
    let notes = folder.join("notes.jsonl");
    std::fs::write(&notes, b"stray\n").unwrap();
    let legacy = ws.events_dir.join("arbitrary-name").join("000001.jsonl");
    std::fs::create_dir_all(legacy.parent().unwrap()).unwrap();
    std::fs::write(&legacy, b"legacy\n").unwrap();

    assert_eq!(segment_files(&ws).unwrap(), std::slice::from_ref(&first));
    assert_eq!(active_segment(&ws, replica).unwrap(), first);
    let created = Event::new(&id(2), "create")
        .replica(replica.as_str())
        .deps(&[&id(1)])
        .data(json!({"key": "ex-1", "fields": {"title": "after"}}))
        .json();
    append_events(&ws, replica, [&created]).unwrap();
    let mut expected = initial;
    expected.extend(encode_events(&[created]).unwrap());
    assert_eq!(std::fs::read(&first).unwrap(), expected);
    assert_eq!(std::fs::read(&notes).unwrap(), b"stray\n");
    assert_eq!(std::fs::read(&legacy).unwrap(), b"legacy\n");
}

#[test]
fn append_rejects_non_canonical_or_case_conflicting_replica_destinations() {
    let root = tempfile::tempdir().unwrap();
    let ws = Workspace::new(
        crate::settings(root.path(), &[]),
        "rotation",
        None,
        None,
        Configuration::default(),
    )
    .unwrap();
    let init = Event::new(&id(1), "init")
        .replica("0000aa01")
        .data(json!({"prefix": "ex"}))
        .json();
    for bad in ["a", "0000AA01", "..", "arbitrary-name"] {
        assert!(beadroll_core::id::ReplicaId::parse(bad).is_none());
        let invalid = Event::new(&id(1), "init").replica(bad).json();
        assert_eq!(
            validated_attempt_path(&ws, &[invalid])
                .unwrap_err()
                .code()
                .as_str(),
            "IDENTITY"
        );
        assert!(!ws.events_dir.join(bad).exists());
    }
    let uppercase = ws.events_dir.join("0000AA01");
    std::fs::create_dir_all(&uppercase).unwrap();
    let error = append_events(&ws, writer_id("0000aa01"), [&init]).unwrap_err();
    assert_eq!(error.code().as_str(), "IO");
    assert!(error.to_string().contains("0000AA01"), "{error}");
    assert!(!uppercase.join("000001.jsonl").exists());

    std::fs::remove_dir_all(&uppercase).unwrap();
    let folder = ws.events_dir.join("0000aa01");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("000001.JSONL"), b"stray\n").unwrap();
    let error = append_events(&ws, writer_id("0000aa01"), [&init]).unwrap_err();
    assert_eq!(error.code().as_str(), "IO");
    assert!(error.to_string().contains("000001.JSONL"), "{error}");
}

#[test]
fn misplaced_events_in_excluded_jsonl_files_fail_closed_with_safe_guidance() {
    let root = tempfile::tempdir().unwrap();
    let ws = Workspace::new(
        crate::settings(root.path(), &[]),
        "rotation",
        None,
        None,
        Configuration::default(),
    )
    .unwrap();
    let replica = writer_id("0000aa01");
    let folder = ws.events_dir.join(replica.as_str());
    std::fs::create_dir_all(&folder).unwrap();
    let init = Event::new(&id(1), "init")
        .replica(replica.as_str())
        .data(json!({"prefix": "ex"}))
        .json();
    append_events(&ws, replica, [&init]).unwrap();

    let created = Event::new(&id(2), "create")
        .replica(replica.as_str())
        .deps(&[&id(1)])
        .data(json!({"key": "ex-1", "fields": {"title": "trapped"}}))
        .json();
    let mut mixed = b"unrelated header\n".to_vec();
    mixed.extend(encode_events([&created]).unwrap());
    for name in ["notes.jsonl", "000002.JSONL", "000001a.jsonl"] {
        let excluded = folder.join(name);
        std::fs::write(&excluded, &mixed).unwrap();
        for error in [
            segment_files(&ws).unwrap_err(),
            active_segment(&ws, replica).unwrap_err(),
            append_events(&ws, replica, [&created]).unwrap_err(),
        ] {
            assert_eq!(error.code().as_str(), "IO");
            let text = error.to_string();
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
    let ws = Workspace::new(
        crate::settings(root.path(), &[]),
        "rotation",
        None,
        None,
        Configuration::default(),
    )
    .unwrap();
    let replica = writer_id("0000aa01");
    let folder = ws.events_dir.join(replica.as_str());
    std::fs::create_dir_all(&folder).unwrap();
    let blocked = folder.join("notes.jsonl");
    symlink(&blocked, &blocked).unwrap();
    let error = segment_files(&ws).unwrap_err();
    assert_eq!(error.code().as_str(), "IO");
    assert!(error.to_string().contains("notes.jsonl"), "{error}");
}

#[test]
fn write_attempt_file_rejects_noncanonical_paths_under_events_while_allowing_pending() {
    let root = tempfile::tempdir().unwrap();
    let ws = Workspace::new(
        crate::settings(root.path(), &[]),
        "rotation",
        None,
        None,
        Configuration::default(),
    )
    .unwrap();
    let claim = [Event::new(&id(1), "claim").replica("0000aa01").json()];
    for (rel, expected_code) in [
        ("a/claims/0190-ab.json", "IDENTITY"),
        ("0000AA01/claims/0190-ab.json", "IDENTITY"),
        ("0000aa01/other/0190-ab.json", "VALIDATION"),
        ("0000aa01/claims/UPPER.json", "VALIDATION"),
        ("0000aa01/claims/sub/0190-ab.json", "VALIDATION"),
    ] {
        let bad = ws.events_dir.join(rel);
        let error = write_attempt_file(&ws, &bad, &claim).unwrap_err();
        assert_eq!(error.code().as_str(), expected_code, "{rel}: {error}");
        assert!(!bad.exists(), "{rel} must not be created");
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
        let error = write_attempt_file(&ws, &bad, &claim).unwrap_err();
        assert_eq!(
            error.code().as_str(),
            "VALIDATION",
            "{}: {error}",
            bad.display()
        );
        assert!(!bad.exists(), "{} must not be created", bad.display());
    }
    let pending = pending_dir(&ws).join(format!("{}.json", id(1)));
    write_attempt_file(&ws, &pending, &claim).unwrap();
    assert!(pending.exists());
}

#[test]
fn validated_attempt_path_checks_raw_fields_before_joining() {
    let root = tempfile::tempdir().unwrap();
    let ws = Workspace::new(
        crate::settings(root.path(), &[]),
        "rotation",
        None,
        None,
        Configuration::default(),
    )
    .unwrap();
    let other_dir = ws.events_dir.join("0000aa01");
    std::fs::create_dir_all(other_dir.join("claims")).unwrap();

    // An absolute replica naming an existing canonical replica folder must be rejected
    // before Path::join discards ws.events_dir.
    let abs_replica = [Event::new(&id(1), "claim")
        .replica(&other_dir.to_string_lossy())
        .json()];
    let err = validated_attempt_path(&ws, &abs_replica).unwrap_err();
    assert_eq!(err.code().as_str(), "IDENTITY", "{err}");

    let forged_id = other_dir.join("claims").join(id(1));
    let abs_id = [Event::new(&forged_id.to_string_lossy(), "claim")
        .replica("0000bb02")
        .json()];
    let err = validated_attempt_path(&ws, &abs_id).unwrap_err();
    assert_eq!(err.code().as_str(), "VALIDATION", "{err}");

    let mixed = [
        Event::new(&id(1), "claim").replica("0000aa01").json(),
        Event::new(&id(2), "update").replica("0000bb02").json(),
    ];
    let err = validated_attempt_path(&ws, &mixed).unwrap_err();
    assert_eq!(err.code().as_str(), "VALIDATION", "{err}");

    let ok = [Event::new(&id(1), "claim").replica("0000aa01").json()];
    assert_eq!(
        validated_attempt_path(&ws, &ok).unwrap().path(),
        other_dir.join("claims").join(format!("{}.json", id(1)))
    );
}

#[test]
fn check_attempt_target_and_writes_reject_symlinked_journal_directories() {
    let root = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let ws = Workspace::new(
        crate::settings(root.path(), &[]),
        "symlink-preflight",
        None,
        None,
        Configuration::default(),
    )
    .unwrap();
    let replica = writer_id("0000aa01");
    let machine_dir = ws.events_dir.join(replica.as_str());
    std::fs::create_dir_all(&machine_dir).unwrap();
    let claims_dir = machine_dir.join("claims");
    let claim_id = id(1);
    let claim = [Event::new(&claim_id, "claim")
        .replica(replica.as_str())
        .json()];
    let confirmed = claims_dir.join(format!("{claim_id}.json"));

    symlink(outside.path(), &claims_dir).unwrap();
    let err = check_attempt_target(&ws, &confirmed).unwrap_err();
    assert_eq!(err.code().as_str(), "IO", "{err}");
    assert!(err.to_string().contains("not symbolic links"), "{err}");
    let err = write_attempt_file(&ws, &confirmed, &claim).unwrap_err();
    assert_eq!(err.code().as_str(), "IO", "{err}");
    assert!(!outside.path().join(format!("{claim_id}.json")).exists());
    std::fs::remove_file(&claims_dir).unwrap();

    symlink(outside.path().join("dangling"), &claims_dir).unwrap();
    let err = check_attempt_target(&ws, &confirmed).unwrap_err();
    assert_eq!(err.code().as_str(), "IO", "{err}");
    assert!(err.to_string().contains("not symbolic links"), "{err}");
    std::fs::remove_file(&claims_dir).unwrap();

    std::fs::create_dir(&claims_dir).unwrap();
    std::fs::create_dir(&confirmed).unwrap();
    let err = check_attempt_target(&ws, &confirmed).unwrap_err();
    assert_eq!(err.code().as_str(), "IO", "{err}");
    std::fs::remove_dir(&confirmed).unwrap();
    symlink(outside.path().join("leaf.json"), &confirmed).unwrap();
    let err = check_attempt_target(&ws, &confirmed).unwrap_err();
    assert_eq!(err.code().as_str(), "IO", "{err}");
    std::fs::remove_file(&confirmed).unwrap();

    std::fs::remove_dir(&claims_dir).unwrap();
    std::fs::remove_dir(&machine_dir).unwrap();
    symlink(outside.path(), &machine_dir).unwrap();
    for error in [
        check_attempt_target(&ws, &confirmed).unwrap_err(),
        active_segment(&ws, replica).unwrap_err(),
        append_events(&ws, replica, &claim).unwrap_err(),
    ] {
        assert_eq!(error.code().as_str(), "IO", "{error}");
    }
    assert!(!outside.path().join("000001.jsonl").exists());
    std::fs::remove_file(&machine_dir).unwrap();

    std::fs::create_dir(&machine_dir).unwrap();
    let outside_seg = outside.path().join("outside.jsonl");
    std::fs::write(&outside_seg, br#"{"external":1}"#).unwrap();
    let seg_link = machine_dir.join("000001.jsonl");
    symlink(&outside_seg, &seg_link).unwrap();
    assert_eq!(
        repair_tail(&ws, &seg_link).unwrap_err().code().as_str(),
        "IO"
    );
    assert!(
        std::fs::symlink_metadata(&seg_link)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(
        extend_segment(&seg_link, b"more\n")
            .unwrap_err()
            .code()
            .as_str(),
        "IO"
    );
    assert_eq!(
        append_events(&ws, replica, &claim)
            .unwrap_err()
            .code()
            .as_str(),
        "IO"
    );
    assert_eq!(std::fs::read(&outside_seg).unwrap(), br#"{"external":1}"#);
    std::fs::remove_file(&seg_link).unwrap();
    std::fs::remove_dir(&machine_dir).unwrap();

    let pending = pending_dir(&ws);
    symlink(outside.path(), &pending).unwrap();
    let pending_file = pending.join(format!("{claim_id}.json"));
    let err = check_attempt_target(&ws, &pending_file).unwrap_err();
    assert_eq!(err.code().as_str(), "IO", "{err}");
    assert!(err.to_string().contains("not symbolic links"), "{err}");
}
