use std::os::unix::fs::PermissionsExt as _;

use beadroll_core::json::Object;
use beadroll_store::{
    Workspace, active_segment, append_events, encode_events, pending_dir, segment_files,
    write_attempt_file,
};
use beadroll_test_support::events::{Event, id};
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
            Object::new(),
        )
        .unwrap();
        let replica = "0000aa01";
        let folder = ws.events_dir.join(replica);
        std::fs::create_dir_all(&folder).unwrap();
        let original = Event::new(&id(1), "init")
            .replica(replica)
            .data(json!({"prefix": "ex"}))
            .json();
        let bytes = encode_events(&[original]).unwrap();
        let path = folder.join(format!("{last}.jsonl"));
        std::fs::write(&path, &bytes).unwrap();
        let next = Event::new(&id(2), "create")
            .replica(replica)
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
            Object::new(),
        )
        .unwrap()
    };
    let ws = settings("1");
    let replica = "0000aa01";
    let folder = ws.events_dir.join(replica);
    std::fs::create_dir_all(&folder).unwrap();
    let original = Event::new(&id(1), "init")
        .replica(replica)
        .data(json!({"prefix": "ex"}))
        .json();
    let bytes = encode_events(&[original]).unwrap();
    let path = folder.join("999999.jsonl");
    std::fs::write(&path, &bytes).unwrap();
    let next = Event::new(&id(2), "create")
        .replica(replica)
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
        Object::new(),
    )
    .unwrap();
    let replica = "0000aa01";
    let folder = ws.events_dir.join(replica);
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join(".jsonl"), b"").unwrap();
    let first = folder.join("000001.jsonl");
    assert_eq!(active_segment(&ws, replica).unwrap(), first);
    let init = Event::new(&id(1), "init")
        .replica(replica)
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
        Object::new(),
    )
    .unwrap();
    let replica = "0000aa01";
    let folder = ws.events_dir.join(replica);
    std::fs::create_dir_all(&folder).unwrap();
    let first = folder.join("000001.jsonl");
    let init = Event::new(&id(1), "init")
        .replica(replica)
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
        .replica(replica)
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
        Object::new(),
    )
    .unwrap();
    let init = Event::new(&id(1), "init")
        .replica("0000aa01")
        .data(json!({"prefix": "ex"}))
        .json();
    for bad in ["a", "0000AA01", "..", "arbitrary-name"] {
        assert_eq!(
            active_segment(&ws, bad).unwrap_err().code().as_str(),
            "IDENTITY"
        );
        assert_eq!(
            append_events(&ws, bad, [&init])
                .unwrap_err()
                .code()
                .as_str(),
            "IDENTITY"
        );
        assert!(!ws.events_dir.join(bad).exists());
    }
    let uppercase = ws.events_dir.join("0000AA01");
    std::fs::create_dir_all(&uppercase).unwrap();
    let error = append_events(&ws, "0000aa01", [&init]).unwrap_err();
    assert_eq!(error.code().as_str(), "IO");
    assert!(error.to_string().contains("0000AA01"), "{error}");
    assert!(!uppercase.join("000001.jsonl").exists());

    std::fs::remove_dir_all(&uppercase).unwrap();
    let folder = ws.events_dir.join("0000aa01");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("000001.JSONL"), b"stray\n").unwrap();
    let error = append_events(&ws, "0000aa01", [&init]).unwrap_err();
    assert_eq!(error.code().as_str(), "IO");
    assert!(error.to_string().contains("000001.JSONL"), "{error}");
}

#[test]
fn misplaced_events_in_an_unnumbered_jsonl_file_are_surfaced_with_recovery_target() {
    let root = tempfile::tempdir().unwrap();
    let ws = Workspace::new(
        crate::settings(root.path(), &[]),
        "rotation",
        None,
        None,
        Object::new(),
    )
    .unwrap();
    let replica = "0000aa01";
    let folder = ws.events_dir.join(replica);
    std::fs::create_dir_all(&folder).unwrap();
    let init = Event::new(&id(1), "init")
        .replica(replica)
        .data(json!({"prefix": "ex"}))
        .json();
    append_events(&ws, replica, [&init]).unwrap();

    let created = Event::new(&id(2), "create")
        .replica(replica)
        .deps(&[&id(1)])
        .data(json!({"key": "ex-1", "fields": {"title": "trapped"}}))
        .json();
    let mut mixed = b"unrelated header\n".to_vec();
    mixed.extend(encode_events([&created]).unwrap());
    let notes = folder.join("notes.jsonl");
    std::fs::write(&notes, &mixed).unwrap();

    for error in [
        segment_files(&ws).unwrap_err(),
        active_segment(&ws, replica).unwrap_err(),
        append_events(&ws, replica, [&created]).unwrap_err(),
    ] {
        assert_eq!(error.code().as_str(), "IO");
        let text = error.to_string();
        assert!(text.contains("notes.jsonl"), "{text}");
        assert!(text.contains("000002.jsonl"), "{text}");
        assert!(text.contains("1 journal event"), "{text}");
    }

    // When 999999.jsonl is last with a whole tail, advise append-only, never rename.
    std::fs::write(folder.join("999999.jsonl"), b"").unwrap();
    let append_only = segment_files(&ws).unwrap_err().to_string();
    assert!(append_only.contains("999999.jsonl"), "{append_only}");
    assert!(append_only.contains("do not overwrite"), "{append_only}");
    assert!(!append_only.contains("rename"), "{append_only}");

    // When 999999.jsonl has a torn or unterminated tail, advise preserving both files until repaired.
    std::fs::write(folder.join("999999.jsonl"), b"{\"torn").unwrap();
    let torn_dest = segment_files(&ws).unwrap_err().to_string();
    assert!(torn_dest.contains("999999.jsonl"), "{torn_dest}");
    assert!(torn_dest.contains("preserve both files"), "{torn_dest}");
    assert!(torn_dest.contains("tail is repaired"), "{torn_dest}");
}

#[test]
fn misplaced_segment_recovery_preserves_order_and_published_prefixes() {
    let root = tempfile::tempdir().unwrap();
    let ws = Workspace::new(
        crate::settings(root.path(), &[]),
        "rotation",
        None,
        None,
        Object::new(),
    )
    .unwrap();
    let replica = "0000aa01";
    let folder = ws.events_dir.join(replica);
    std::fs::create_dir_all(&folder).unwrap();
    let created = Event::new(&id(2), "create")
        .replica(replica)
        .deps(&[&id(1)])
        .data(json!({"key": "ex-1", "fields": {"title": "trapped"}}))
        .json();
    let bytes = encode_events([&created]).unwrap();

    // Case-misnamed 000001.JSONL beside 000002.jsonl restores to 000001.jsonl (not 000003.jsonl).
    std::fs::write(folder.join("000002.jsonl"), b"").unwrap();
    let upper = folder.join("000001.JSONL");
    std::fs::write(&upper, &bytes).unwrap();
    let case_only = segment_files(&ws).unwrap_err().to_string();
    assert!(case_only.contains("000001.JSONL"), "{case_only}");
    assert!(case_only.contains("000001.jsonl"), "{case_only}");
    assert!(!case_only.contains("000003.jsonl"), "{case_only}");
    assert!(case_only.contains("temporary name"), "{case_only}");
    assert!(!case_only.contains("remove"), "{case_only}");

    // When both 000001.jsonl and 000001.JSONL coexist (case-sensitive FS), do not suggest end-append.
    let canonical_first = folder.join("000001.jsonl");
    if std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&canonical_first)
        .is_ok()
    {
        let ambiguous = segment_files(&ws).unwrap_err().to_string();
        assert!(ambiguous.contains("000001.jsonl"), "{ambiguous}");
        assert!(ambiguous.contains("preserve both files"), "{ambiguous}");
        assert!(ambiguous.contains("published tip"), "{ambiguous}");
        assert!(ambiguous.contains("JOURNAL_FORK"), "{ambiguous}");
        assert!(
            ambiguous.contains("unused ordered numbered segment"),
            "{ambiguous}"
        );
        assert!(!ambiguous.contains("000003.jsonl"), "{ambiguous}");
        std::fs::remove_file(&canonical_first).unwrap();
    }

    // Non-case-variant sorting before existing segments must not suggest appending at the end.
    std::fs::remove_file(&upper).unwrap();
    let early = folder.join("000001a.jsonl");
    std::fs::write(&early, &bytes).unwrap();
    let manual_order = segment_files(&ws).unwrap_err().to_string();
    assert!(manual_order.contains("000001a.jsonl"), "{manual_order}");
    assert!(
        manual_order.contains("do not append it at the end"),
        "{manual_order}"
    );
    assert!(manual_order.contains("published tip"), "{manual_order}");
    assert!(manual_order.contains("JOURNAL_FORK"), "{manual_order}");
    assert!(
        manual_order.contains("unused ordered numbered segment"),
        "{manual_order}"
    );
}

#[test]
fn unreadable_excluded_jsonl_file_surfaces_io_error() {
    let root = tempfile::tempdir().unwrap();
    let ws = Workspace::new(
        crate::settings(root.path(), &[]),
        "rotation",
        None,
        None,
        Object::new(),
    )
    .unwrap();
    let replica = "0000aa01";
    let folder = ws.events_dir.join(replica);
    std::fs::create_dir_all(&folder).unwrap();
    let created = Event::new(&id(2), "create")
        .replica(replica)
        .deps(&[&id(1)])
        .data(json!({"key": "ex-1", "fields": {"title": "trapped"}}))
        .json();
    let bytes = encode_events([&created]).unwrap();
    let blocked = folder.join("notes.jsonl");
    std::fs::write(&blocked, &bytes).unwrap();
    std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o000)).unwrap();
    if std::fs::File::open(&blocked).is_err() {
        let error = segment_files(&ws).unwrap_err();
        assert_eq!(error.code().as_str(), "IO");
        assert!(error.to_string().contains("notes.jsonl"), "{error}");
    }
    std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o600)).unwrap();
}

#[test]
fn write_attempt_file_rejects_noncanonical_paths_under_events_while_allowing_pending() {
    let root = tempfile::tempdir().unwrap();
    let ws = Workspace::new(
        crate::settings(root.path(), &[]),
        "rotation",
        None,
        None,
        Object::new(),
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
    let pending = pending_dir(&ws).join(format!("{}.json", id(1)));
    write_attempt_file(&ws, &pending, &claim).unwrap();
    assert!(pending.exists());
}
