use std::collections::BTreeSet;

use beadroll_test_support::{Json, Machine, code, parse_json};

use super::set_up;
use super::tree_entries::{
    PLANTED_ATTEMPT_ID, assert_clean_sync, folder_names, issue_titles, plant_named_machine_folder,
    planted_blobs_for, planted_lines_for, planted_machine_tree, publish_events_tree_on,
    raw_tree_entry, raw_tree_entry_literal,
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
        assert!(message.contains("published tip"), "{args:?}: {message}");
        assert!(message.contains("0600"), "{args:?}: {message}");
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

#[test]
fn claim_preflights_confirmed_destination_before_publishing() {
    let sandbox = crate::sandbox();
    let a = set_up(&sandbox);
    let key = a.bead(["list", "--all"]).unwrap()["issues"][0]["id"]
        .as_str()
        .expect("an issue key")
        .to_owned();
    let b = Machine::new(&sandbox, "claim-b");
    std::fs::create_dir_all(b.home()).unwrap();
    std::fs::write(
        b.home().join("replica.json"),
        "{\"id\": \"0000bb02\", \"alias\": \"claim-b\"}",
    )
    .unwrap();
    b.bead(["sync"]);
    let b_upper = "0000BB02";
    let tip_before = sandbox.origin_plumbing(&["rev-parse", "refs/beads/journal"], None);
    let upper_dir = b.store().join("events").join(b_upper);
    std::fs::create_dir_all(&upper_dir).unwrap();

    let failed = b.run(["claim", &key, "--json"]);
    assert_eq!(code(&failed), "IO", "{}", failed.stderr);
    let message = parse_json(&failed.stderr).expect("a JSON error")["error"]["message"]
        .as_str()
        .expect("an error message")
        .to_owned();
    assert!(message.contains(b_upper), "{message}");
    assert_eq!(
        sandbox.origin_plumbing(&["rev-parse", "refs/beads/journal"], None),
        tip_before,
        "claim must fail before pushing to the remote"
    );
    let pending = b.store().join("pending");
    let left = std::fs::read_dir(&pending)
        .map(|entries| entries.count())
        .unwrap_or(0);
    assert_eq!(left, 0, "no pending attempt files left behind");
    a.bead(["sync"]);
    assert!(a.show(&key).get("claim").is_none());
}

#[test]
fn misplaced_attempt_filename_is_surfaced_and_recoverable() {
    let sandbox = crate::sandbox();
    let a = set_up(&sandbox);
    let b = Machine::new(&sandbox, "claim-recover-b");
    b.bead(["sync"]);
    let key = a.bead(["list", "--all"]).unwrap()["issues"][0]["id"]
        .as_str()
        .expect("an issue key")
        .to_owned();
    let claimed = a
        .cmd(["claim", &key, "--offline", "--json"])
        .env("BEAD_FAILPOINTS", "clock@always=at(1850000000000000000)")
        .run();
    assert_eq!(claimed.returncode(), 0, "{}", claimed.stderr);
    let claims_dir = a.store().join("events").join(a.replica_id()).join("claims");
    let canonical = std::fs::read_dir(&claims_dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.extension().is_some_and(|ext| ext == "json"))
        .expect("an offline claim file");
    let file_name = canonical.file_name().unwrap().to_str().unwrap().to_owned();
    let stem = file_name.strip_suffix(".json").unwrap();
    let upper = claims_dir.join(format!("{}.json", stem.to_ascii_uppercase()));
    let temp = claims_dir.join("claim-case-temp.tmp");
    std::fs::rename(&canonical, &temp).unwrap();
    std::fs::rename(&temp, &upper).unwrap();

    for args in [
        &["list", "--json"][..],
        &["info", "--json"][..],
        &["sync", "--json"][..],
    ] {
        let failed = a.run(args);
        assert_eq!(code(&failed), "IO", "{args:?}: {}", failed.stderr);
        let message = parse_json(&failed.stderr).expect("a JSON error")["error"]["message"]
            .as_str()
            .expect("an error message")
            .to_owned();
        assert!(
            message.contains(&stem.to_ascii_uppercase()),
            "{args:?}: {message}"
        );
        assert!(
            message.contains("claims/<event-id>.json"),
            "{args:?}: {message}"
        );
        assert!(message.contains("0600"), "{args:?}: {message}");
    }

    std::fs::rename(&upper, &temp).unwrap();
    std::fs::rename(&temp, &canonical).unwrap();
    assert_eq!(
        a.show(&key)["provisional_claims"]
            .as_array()
            .map(<[Json]>::len),
        Some(1)
    );
    a.bead(["sync"]);
    b.bead(["sync"]);
    assert_eq!(
        b.show(&key)["provisional_claims"]
            .as_array()
            .map(<[Json]>::len),
        Some(1)
    );
}

#[test]
fn duplicate_replica_directories_in_remote_tree_are_repaired_on_sync() {
    let sandbox = crate::sandbox();
    let a = set_up(&sandbox);
    a.bead(["create", "second", "--offline"]);
    let own = a.replica_id();
    let own_dir = a.store().join("events").join(&own);
    let first = own_dir.join("000001.jsonl");
    let full = std::fs::read_to_string(&first).unwrap();
    let mut lines: Vec<&str> = full.lines().collect();
    let second_line = format!("{}\n", lines.pop().expect("second create"));
    let first_bytes = format!("{}\n", lines.join("\n"));
    std::fs::write(&first, &first_bytes).unwrap();
    std::fs::write(own_dir.join("000002.jsonl"), &second_line).unwrap();
    a.bead(["sync"]);

    let tip = sandbox.origin_plumbing(&["rev-parse", "refs/beads/journal"], None);
    let blob_one = sandbox.origin_plumbing(
        &["rev-parse", &format!("{tip}:events/{own}/000001.jsonl")],
        None,
    );
    let blob_two = sandbox.origin_plumbing(
        &["rev-parse", &format!("{tip}:events/{own}/000002.jsonl")],
        None,
    );
    let tree_one = sandbox.origin_plumbing(
        &["mktree"],
        Some(format!("100644 blob {blob_one}\t000001.jsonl\n").as_bytes()),
    );
    let tree_two = sandbox.origin_plumbing(
        &["mktree"],
        Some(format!("100644 blob {blob_two}\t000002.jsonl\n").as_bytes()),
    );
    let raw_events = [
        raw_tree_entry("40000", own.as_bytes(), &tree_one),
        raw_tree_entry("40000", own.as_bytes(), &tree_two),
    ]
    .concat();
    let dup_events = sandbox.origin_plumbing(
        &["hash-object", "-t", "tree", "--literally", "-w", "--stdin"],
        Some(&raw_events),
    );
    let dup_tip = publish_events_tree_on(&sandbox, "refs/beads/journal", &tip, &dup_events);

    a.bead(["sync"]);
    let repaired_tip = sandbox.origin_plumbing(&["rev-parse", "refs/beads/journal"], None);
    assert_ne!(
        repaired_tip, dup_tip,
        "sync must repair duplicate replica directories"
    );
    let events_listing = sandbox.origin_plumbing(
        &["ls-tree", "--name-only", "refs/beads/journal:events"],
        None,
    );
    assert_eq!(events_listing.lines().collect::<Vec<_>>(), [own.as_str()]);
    let fresh = Machine::new(&sandbox, "fresh-after-dup");
    fresh.bead(["sync"]);
    assert_eq!(
        issue_titles(&fresh),
        BTreeSet::from(["published".to_owned(), "second".to_owned()])
    );

    // Unsorted replica tree (000002.jsonl before 000001.jsonl) must also be repaired on sync.
    let raw_unsorted = [
        raw_tree_entry("100644", b"000002.jsonl", &blob_two),
        raw_tree_entry("100644", b"000001.jsonl", &blob_one),
    ]
    .concat();
    let unsorted_machine = sandbox.origin_plumbing(
        &["hash-object", "-t", "tree", "--literally", "-w", "--stdin"],
        Some(&raw_unsorted),
    );
    let unsorted_events = sandbox.origin_plumbing(
        &["mktree"],
        Some(format!("040000 tree {unsorted_machine}\t{own}\n").as_bytes()),
    );
    let current_tip = sandbox.origin_plumbing(&["rev-parse", "refs/beads/journal"], None);
    let unsorted_tip = publish_events_tree_on(
        &sandbox,
        "refs/beads/journal",
        &current_tip,
        &unsorted_events,
    );
    a.bead(["sync"]);
    let sorted_tip = sandbox.origin_plumbing(&["rev-parse", "refs/beads/journal"], None);
    assert_ne!(
        sorted_tip, unsorted_tip,
        "sync must repair unsorted tree entries"
    );
    let machine_entries: Vec<String> = sandbox
        .origin_plumbing(
            &[
                "ls-tree",
                "--name-only",
                &format!("refs/beads/journal:events/{own}"),
            ],
            None,
        )
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(machine_entries, ["000001.jsonl", "000002.jsonl"]);
}

#[test]
fn non_canonical_directory_mode_and_manifest_in_remote_tree_are_repaired_on_sync() {
    let sandbox = crate::sandbox();
    let a = set_up(&sandbox);
    let own = a.replica_id();
    let tip = sandbox.origin_plumbing(&["rev-parse", "refs/beads/journal"], None);
    let good_machine =
        sandbox.origin_plumbing(&["rev-parse", &format!("{tip}:events/{own}")], None);
    let (legacy_seg, legacy_att) =
        planted_blobs_for(&sandbox, "legacy-box", "ex-legacy", "legacy-only");
    let legacy_folder = planted_machine_tree(&sandbox, &legacy_seg, &legacy_att);
    for (label, mode) in [("dir-40755", "40755"), ("zero-padded-040000", "040000")] {
        let current_tip = sandbox.origin_plumbing(&["rev-parse", "refs/beads/journal"], None);
        let raw_mode_events = [
            raw_tree_entry_literal(mode, own.as_bytes(), &good_machine),
            raw_tree_entry("40000", b"legacy-box", &legacy_folder),
        ]
        .concat();
        let bad_mode_events = sandbox.origin_plumbing(
            &["hash-object", "-t", "tree", "--literally", "-w", "--stdin"],
            Some(&raw_mode_events),
        );
        let bad_mode_tip = publish_events_tree_on(
            &sandbox,
            "refs/beads/journal",
            &current_tip,
            &bad_mode_events,
        );
        a.bead(["sync"]);
        let fixed_mode_tip = sandbox.origin_plumbing(&["rev-parse", "refs/beads/journal"], None);
        assert_ne!(
            fixed_mode_tip, bad_mode_tip,
            "{label}: sync must repair non-canonical directory mode"
        );
        let events_mode = sandbox.origin_plumbing(&["ls-tree", "refs/beads/journal:events"], None);
        assert!(
            events_mode.starts_with(&format!("040000 tree {good_machine}\t{own}")),
            "{label}: {events_mode}"
        );
    }

    // A differently serialized manifest (missing trailing newline) alongside a legacy folder must be repaired.
    let events_rows =
        format!("040000 tree {good_machine}\t{own}\n040000 tree {legacy_folder}\tlegacy-box\n");
    let events_tree = sandbox.origin_plumbing(&["mktree"], Some(events_rows.as_bytes()));
    let manifest_text = sandbox.origin_plumbing(
        &["cat-file", "blob", "refs/beads/journal:manifest.json"],
        None,
    );
    let uncanonical_manifest = sandbox.origin_plumbing(
        &["hash-object", "-w", "--stdin"],
        Some(manifest_text.trim_end().as_bytes()),
    );
    let top_rows = format!(
        "040000 tree {events_tree}\tevents\n100644 blob {uncanonical_manifest}\tmanifest.json\n"
    );
    let top_tree = sandbox.origin_plumbing(&["mktree"], Some(top_rows.as_bytes()));
    let current_tip = sandbox.origin_plumbing(&["rev-parse", "refs/beads/journal"], None);
    let bad_manifest_tip = sandbox.origin_plumbing(
        &[
            "commit-tree",
            &top_tree,
            "-p",
            &current_tip,
            "-m",
            "bad manifest",
        ],
        None,
    );
    sandbox.origin_plumbing(
        &["update-ref", "refs/beads/journal", &bad_manifest_tip],
        None,
    );
    a.bead(["sync"]);
    let fixed_manifest_tip = sandbox.origin_plumbing(&["rev-parse", "refs/beads/journal"], None);
    assert_ne!(
        fixed_manifest_tip, bad_manifest_tip,
        "sync must repair non-canonical manifest bytes"
    );
    let repaired_manifest =
        sandbox.origin_plumbing(&["rev-parse", "refs/beads/journal:manifest.json"], None);
    assert_ne!(repaired_manifest, uncanonical_manifest);
}

#[test]
fn directory_occupying_segment_path_is_repaired_on_sync() {
    let sandbox = crate::sandbox();
    let a = set_up(&sandbox);
    let own = a.replica_id();
    let (legacy_seg, legacy_att) =
        planted_blobs_for(&sandbox, "legacy-box", "ex-legacy", "legacy-only");
    let legacy_folder = planted_machine_tree(&sandbox, &legacy_seg, &legacy_att);
    let empty_tree = sandbox.origin_plumbing(&["mktree"], Some(b""));
    let first_blob = sandbox.origin_plumbing(
        &[
            "rev-parse",
            &format!("refs/beads/journal:events/{own}/000001.jsonl"),
        ],
        None,
    );
    let dir_segment_machine = sandbox.origin_plumbing(
        &["mktree"],
        Some(
            format!(
                "100644 blob {first_blob}\t000001.jsonl\n040000 tree {empty_tree}\t000002.jsonl\n"
            )
            .as_bytes(),
        ),
    );
    let dir_segment_events = sandbox.origin_plumbing(
        &["mktree"],
        Some(
            format!(
                "040000 tree {dir_segment_machine}\t{own}\n040000 tree {legacy_folder}\tlegacy-box\n"
            )
            .as_bytes(),
        ),
    );
    let current_tip = sandbox.origin_plumbing(&["rev-parse", "refs/beads/journal"], None);
    let dir_segment_tip = publish_events_tree_on(
        &sandbox,
        "refs/beads/journal",
        &current_tip,
        &dir_segment_events,
    );
    a.bead(["sync"]);
    let fixed_dir_tip = sandbox.origin_plumbing(&["rev-parse", "refs/beads/journal"], None);
    assert_ne!(
        fixed_dir_tip, dir_segment_tip,
        "sync must repair a directory occupying a segment path"
    );
    let own_entries: Vec<String> = sandbox
        .origin_plumbing(
            &[
                "ls-tree",
                "--name-only",
                &format!("refs/beads/journal:events/{own}"),
            ],
            None,
        )
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(own_entries, ["000001.jsonl"]);
}
