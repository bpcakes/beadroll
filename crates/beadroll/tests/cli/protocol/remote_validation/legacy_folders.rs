use std::collections::BTreeSet;

use beadroll_test_support::{Json, Machine, code, parse_json};

use super::set_up;
use super::tree_entries::{
    PLANTED_ATTEMPT_ID, assert_clean_sync, folder_names, issue_titles, plant_named_machine_folder,
    planted_blobs_for, planted_lines_for, planted_machine_tree, publish_events_tree_on,
    raw_tree_entry,
};

#[test]
fn non_replica_machine_folders_in_the_remote_tree_are_ignored_and_do_not_break_sync() {
    let sandbox = crate::sandbox();
    let existing = set_up(&sandbox);
    let (segment_blob, attempt_blob) =
        planted_blobs_for(&sandbox, "ffffffff", "ex-planted", "planted");
    let planted_folder = planted_machine_tree(&sandbox, &segment_blob, &attempt_blob);
    let expected_folders = folder_names(&existing.store().join("events"));
    let mut expected_titles = BTreeSet::from(["published".to_owned()]);

    let cases: [(&str, &[u8]); 7] = [
        ("newline", b"bad\nname"),
        ("tab", b"bad\tname"),
        ("quote", b"\"quoted\""),
        ("uppercase", b"0000AB01"),
        ("arbitrary", b"arbitrary-name"),
        ("space", b"bad name"),
        ("linesep", "line\u{2028}sep".as_bytes()),
    ];
    for (label, name) in cases {
        let planted_tip = plant_named_machine_folder(&sandbox, name, &planted_folder);
        let fresh = Machine::new(&sandbox, &format!("fresh-{label}"));
        assert_clean_sync(
            &fresh,
            &expected_folders,
            &expected_titles,
            &format!("fresh {label}"),
        );
        assert_eq!(
            sandbox.origin_plumbing(&["rev-parse", "refs/beads/journal"], None),
            planted_tip,
            "fresh no-op {label} should preserve the ref"
        );

        assert_clean_sync(
            &existing,
            &expected_folders,
            &expected_titles,
            &format!("existing {label}"),
        );
        assert_eq!(
            sandbox.origin_plumbing(&["rev-parse", "refs/beads/journal"], None),
            planted_tip,
            "existing no-op {label} should preserve the ref"
        );

        let title = format!("after-{label}");
        existing.bead(["create", &title]);
        expected_titles.insert(title);
        assert_clean_sync(
            &existing,
            &expected_folders,
            &expected_titles,
            &format!("publish-after-{label}"),
        );
    }
}

#[test]
fn previously_imported_non_replica_folders_are_not_replayed_published_or_counted() {
    let sandbox = crate::sandbox();
    let a = set_up(&sandbox);
    let b = Machine::new(&sandbox, "clean-b");
    b.bead(["sync"]);

    let (legacy_segment_bytes, legacy_attempt_bytes) =
        planted_lines_for("arbitrary-name", "ex-legacy", "legacy-only");
    let (newline_segment_bytes, _) = planted_lines_for("bad\nname", "ex-newline", "newline-only");
    let legacy_dir = a.store().join("events").join("arbitrary-name");
    let legacy_segment = legacy_dir.join("000001.jsonl");
    let legacy_attempt = legacy_dir
        .join("claims")
        .join(format!("{PLANTED_ATTEMPT_ID}.json"));
    let newline_segment = a
        .store()
        .join("events")
        .join("bad\nname")
        .join("000001.jsonl");
    let stray_notes = a
        .store()
        .join("events")
        .join(a.replica_id())
        .join("notes.jsonl");
    std::fs::create_dir_all(legacy_attempt.parent().unwrap()).unwrap();
    std::fs::write(&legacy_segment, &legacy_segment_bytes).unwrap();
    std::fs::write(&legacy_attempt, &legacy_attempt_bytes).unwrap();
    std::fs::create_dir_all(newline_segment.parent().unwrap()).unwrap();
    std::fs::write(&newline_segment, &newline_segment_bytes).unwrap();
    std::fs::write(&stray_notes, "stray\n").unwrap();

    let info = a.bead(["info"]).unwrap();
    assert!(info.get("unpublished").is_none(), "{info:?}");
    assert_eq!(info["issues"].as_i64(), Some(1), "{info:?}");
    assert_eq!(info["waiting_events"].as_i64(), Some(0), "{info:?}");
    assert_eq!(info["integrity"], Json::Array(Vec::new()), "{info:?}");
    let machines: BTreeSet<&str> = info["events_by_machine"]
        .as_object()
        .expect("events_by_machine")
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(machines, BTreeSet::from([a.replica_id().as_str()]));
    assert_eq!(issue_titles(&a), BTreeSet::from(["published".to_owned()]));

    let tip_before = sandbox.origin_plumbing(&["rev-parse", "refs/beads/journal"], None);
    let sync_a = a.bead(["sync"]).unwrap();
    assert_eq!(sync_a["pushed"].as_i64(), Some(0), "{sync_a:?}");
    assert_eq!(
        sandbox.origin_plumbing(&["rev-parse", "refs/beads/journal"], None),
        tip_before
    );
    b.bead(["sync"]);
    assert_eq!(
        sandbox.origin_plumbing(&["rev-parse", "refs/beads/journal"], None),
        tip_before
    );
    a.bead(["sync"]);
    assert_eq!(
        sandbox.origin_plumbing(&["rev-parse", "refs/beads/journal"], None),
        tip_before
    );

    assert_eq!(
        std::fs::read_to_string(&legacy_segment).unwrap(),
        legacy_segment_bytes
    );
    assert_eq!(
        std::fs::read_to_string(&legacy_attempt).unwrap(),
        legacy_attempt_bytes
    );
    assert_eq!(
        std::fs::read_to_string(&newline_segment).unwrap(),
        newline_segment_bytes
    );
    assert_eq!(std::fs::read_to_string(&stray_notes).unwrap(), "stray\n");

    a.bead(["create", "after"]);
    assert_eq!(std::fs::read_to_string(&stray_notes).unwrap(), "stray\n");
    a.bead(["sync"]);
    let synced_b = b.bead(["sync"]).unwrap();
    assert_eq!(synced_b["waiting_events"].as_i64(), Some(0), "{synced_b:?}");
    let published_folders: BTreeSet<String> = sandbox
        .origin_plumbing(
            &["ls-tree", "--name-only", "refs/beads/journal:events"],
            None,
        )
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(published_folders, BTreeSet::from([a.replica_id()]));
    assert_eq!(
        issue_titles(&b),
        BTreeSet::from(["published".to_owned(), "after".to_owned()])
    );

    let tip_after = sandbox.origin_plumbing(&["rev-parse", "refs/beads/journal"], None);
    a.bead(["sync"]);
    b.bead(["sync"]);
    assert_eq!(
        sandbox.origin_plumbing(&["rev-parse", "refs/beads/journal"], None),
        tip_after
    );
}

#[test]
fn no_op_sync_preserves_remote_ref_with_non_replica_folder() {
    let sandbox = crate::sandbox();
    let a = set_up(&sandbox);
    let (segment_blob, attempt_blob) =
        planted_blobs_for(&sandbox, "legacy-box", "ex-legacy", "legacy-only");
    let legacy_folder = planted_machine_tree(&sandbox, &segment_blob, &attempt_blob);
    let tip_with_legacy = plant_named_machine_folder(&sandbox, b"legacy-box", &legacy_folder);
    let expected_folders = folder_names(&a.store().join("events"));
    let expected_titles = BTreeSet::from(["published".to_owned()]);

    assert_clean_sync(&a, &expected_folders, &expected_titles, "existing no-op 1");
    assert_eq!(
        sandbox.origin_plumbing(&["rev-parse", "refs/beads/journal"], None),
        tip_with_legacy
    );
    let b = Machine::new(&sandbox, "fresh-mixed");
    assert_clean_sync(&b, &expected_folders, &expected_titles, "fresh no-op");
    assert_eq!(
        sandbox.origin_plumbing(&["rev-parse", "refs/beads/journal"], None),
        tip_with_legacy
    );
    assert_clean_sync(&a, &expected_folders, &expected_titles, "existing no-op 2");
    assert_eq!(
        sandbox.origin_plumbing(&["rev-parse", "refs/beads/journal"], None),
        tip_with_legacy
    );

    a.bead(["create", "real-edit"]);
    a.bead(["sync"]);
    let tip_after_edit = sandbox.origin_plumbing(&["rev-parse", "refs/beads/journal"], None);
    assert_ne!(tip_after_edit, tip_with_legacy);
    b.bead(["sync"]);
    assert_eq!(
        issue_titles(&b),
        BTreeSet::from(["published".to_owned(), "real-edit".to_owned()])
    );
}

#[test]
fn case_conflicting_local_folder_stops_merge_before_publication() {
    let sandbox = crate::sandbox();
    let a = set_up(&sandbox);
    let (segment_blob, attempt_blob) =
        planted_blobs_for(&sandbox, "0000ab01", "ex-canonical", "from-canonical");
    let canonical_folder = planted_machine_tree(&sandbox, &segment_blob, &attempt_blob);
    let tip_with_canonical = plant_named_machine_folder(&sandbox, b"0000ab01", &canonical_folder);

    let uppercase_dir = a.store().join("events").join("0000AB01");
    std::fs::create_dir_all(&uppercase_dir).unwrap();
    let failed = a.run(["sync", "--json"]);
    assert_eq!(code(&failed), "IO", "{}", failed.stderr);
    let message = parse_json(&failed.stderr).expect("a JSON error")["error"]["message"]
        .as_str()
        .expect("an error message")
        .to_owned();
    assert!(message.contains("0000AB01"), "{message}");
    assert_eq!(
        sandbox.origin_plumbing(&["rev-parse", "refs/beads/journal"], None),
        tip_with_canonical,
        "conflicting sync must not drop the remote folder"
    );
    assert!(!uppercase_dir.join("000001.jsonl").exists());

    std::fs::remove_dir_all(&uppercase_dir).unwrap();
    let uppercase_claims = a.store().join("events").join("0000ab01").join("CLAIMS");
    std::fs::create_dir_all(&uppercase_claims).unwrap();
    let failed_claims = a.run(["sync", "--json"]);
    assert_eq!(code(&failed_claims), "IO", "{}", failed_claims.stderr);
    let message = parse_json(&failed_claims.stderr).expect("a JSON error")["error"]["message"]
        .as_str()
        .expect("an error message")
        .to_owned();
    assert!(message.contains("CLAIMS"), "{message}");
    assert_eq!(
        sandbox.origin_plumbing(&["rev-parse", "refs/beads/journal"], None),
        tip_with_canonical
    );

    std::fs::remove_dir_all(a.store().join("events").join("0000ab01")).unwrap();
    a.bead(["sync"]);
    assert_eq!(
        issue_titles(&a),
        BTreeSet::from(["published".to_owned(), "from-canonical".to_owned()])
    );

    let coexisting_upper = a.store().join("events").join("0000AB01");
    if std::fs::create_dir(&coexisting_upper).is_ok() {
        let marker = coexisting_upper.join("keep.txt");
        std::fs::write(&marker, "legacy").unwrap();
        let synced = a.run(["sync", "--json"]);
        assert_eq!(synced.returncode(), 0, "{}", synced.stderr);
        assert_eq!(std::fs::read_to_string(&marker).unwrap(), "legacy");
        std::fs::remove_dir_all(&coexisting_upper).unwrap();
    }

    let own_claims_upper = a.store().join("events").join(a.replica_id()).join("CLAIMS");
    std::fs::create_dir_all(&own_claims_upper).unwrap();
    std::fs::write(own_claims_upper.join("1.json"), "{}\n").unwrap();
    for args in [&["info", "--json"][..], &["sync", "--json"][..]] {
        let failed = a.run(args);
        assert_eq!(code(&failed), "IO", "{args:?}: {}", failed.stderr);
        let message = parse_json(&failed.stderr).expect("a JSON error")["error"]["message"]
            .as_str()
            .expect("an error message")
            .to_owned();
        assert!(message.contains("CLAIMS"), "{args:?}: {message}");
    }
    assert_eq!(
        sandbox.origin_plumbing(&["rev-parse", "refs/beads/journal"], None),
        tip_with_canonical,
        "local CLAIMS conflict must stop before publication"
    );
}

#[test]
fn misplaced_events_in_unnumbered_segment_are_surfaced_and_recoverable() {
    let sandbox = crate::sandbox();
    let a = set_up(&sandbox);
    let b = Machine::new(&sandbox, "recover-b");
    b.bead(["sync"]);

    a.bead(["create", "trapped-in-notes", "--offline"]);
    let own_dir = a.store().join("events").join(a.replica_id());
    let first = own_dir.join("000001.jsonl");
    let full = std::fs::read_to_string(&first).unwrap();
    let mut lines: Vec<&str> = full.lines().collect();
    let trapped_line = format!("{}\n", lines.pop().expect("the offline create line"));
    std::fs::write(&first, format!("{}\n", lines.join("\n"))).unwrap();
    let notes = own_dir.join("notes.jsonl");
    std::fs::write(&notes, format!("stray header\n{trapped_line}")).unwrap();

    let export_out = sandbox.root().join("export.jsonl");
    let export_str = export_out.to_string_lossy().into_owned();
    let commands: Vec<Vec<&str>> = vec![
        vec!["list", "--json"],
        vec!["export", "-o", &export_str, "--json"],
        vec!["info", "--json"],
        vec!["sync", "--json"],
        vec!["create", "after", "--json"],
    ];
    for args in commands {
        let failed = a.run(&args);
        assert_eq!(code(&failed), "IO", "{args:?}: {}", failed.stderr);
        let message = parse_json(&failed.stderr).expect("a JSON error")["error"]["message"]
            .as_str()
            .expect("an error message")
            .to_owned();
        assert!(message.contains("notes.jsonl"), "{args:?}: {message}");
        assert!(message.contains("000002.jsonl"), "{args:?}: {message}");
    }

    std::fs::write(own_dir.join("000002.jsonl"), &trapped_line).unwrap();
    std::fs::remove_file(&notes).unwrap();
    let info = a.bead(["info"]).unwrap();
    assert_eq!(info["unpublished"].as_i64(), Some(1), "{info:?}");
    assert_eq!(info["integrity"], Json::Array(Vec::new()), "{info:?}");
    assert_eq!(
        issue_titles(&a),
        BTreeSet::from(["published".to_owned(), "trapped-in-notes".to_owned()])
    );
    a.bead(["sync"]);
    b.bead(["sync"]);
    assert_eq!(
        issue_titles(&b),
        BTreeSet::from(["published".to_owned(), "trapped-in-notes".to_owned()])
    );
}

#[test]
fn non_regular_mode_on_canonical_journal_path_is_repaired_even_with_legacy_folder() {
    let sandbox = crate::sandbox();
    let a = set_up(&sandbox);
    let own = a.replica_id();
    let (legacy_seg, legacy_att) =
        planted_blobs_for(&sandbox, "legacy-box", "ex-legacy", "legacy-only");
    let legacy_folder = planted_machine_tree(&sandbox, &legacy_seg, &legacy_att);
    let blob_sha = sandbox.origin_plumbing(
        &[
            "rev-parse",
            &format!("refs/beads/journal:events/{own}/000001.jsonl"),
        ],
        None,
    );

    for (label, mode) in [
        ("executable", "100755"),
        ("symlink", "120000"),
        ("gitlink", "160000"),
    ] {
        let tip = sandbox.origin_plumbing(&["rev-parse", "refs/beads/journal"], None);
        let raw_machine = raw_tree_entry(mode, b"000001.jsonl", &blob_sha);
        let machine_tree = sandbox.origin_plumbing(
            &["hash-object", "-t", "tree", "--literally", "-w", "--stdin"],
            Some(&raw_machine),
        );
        let events_rows =
            format!("040000 tree {machine_tree}\t{own}\n040000 tree {legacy_folder}\tlegacy-box\n");
        let events_tree = sandbox.origin_plumbing(&["mktree"], Some(events_rows.as_bytes()));
        let bad_tip = publish_events_tree_on(&sandbox, "refs/beads/journal", &tip, &events_tree);

        let synced = a.bead(["sync"]).unwrap();
        let repaired_tip = sandbox.origin_plumbing(&["rev-parse", "refs/beads/journal"], None);
        assert_ne!(
            repaired_tip, bad_tip,
            "{label}: sync must repair non-100644 journal entry ({synced:?})"
        );
        let listed = sandbox.origin_plumbing(
            &["ls-tree", &format!("refs/beads/journal:events/{own}")],
            None,
        );
        assert!(
            listed.starts_with(&format!("100644 blob {blob_sha}\t000001.jsonl")),
            "{label}: {listed}"
        );
        let fresh = Machine::new(&sandbox, &format!("fresh-{label}"));
        fresh.bead(["sync"]);
        assert_eq!(
            issue_titles(&fresh),
            BTreeSet::from(["published".to_owned()]),
            "{label}"
        );
    }
}
