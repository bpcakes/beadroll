use std::collections::BTreeSet;

use beadroll_test_support::{Machine, Sandbox};

use super::fixture::{
    assert_sync_error_in_both_readers, issue_titles, legacy_tree, plant_segment_tag,
    publish_events_tree_on, publish_root_tree_on, raw_tree_entry, raw_tree_entry_literal, set_up,
};

#[track_caller]
fn repair_events(sandbox: &Sandbox, machine: &Machine, events: &str, label: &str) {
    let bad_tip = publish_events_tree_on(
        sandbox,
        "refs/beads/journal",
        &sandbox.journal_tip(),
        events,
    );
    let synced = machine.bead(["sync"]).unwrap();
    assert_ne!(
        sandbox.journal_tip(),
        bad_tip,
        "{label}: sync did not repair the tree ({synced:?})"
    );
}

fn segment_blob(sandbox: &Sandbox, replica: &str, number: usize) -> String {
    let path = format!("refs/beads/journal:events/{replica}/{number:06}.jsonl");
    sandbox.origin_plumbing(&["rev-parse", &path], None)
}

fn replica_entries(sandbox: &Sandbox, replica: &str) -> Vec<String> {
    let path = format!("refs/beads/journal:events/{replica}");
    sandbox
        .origin_plumbing(&["ls-tree", "--name-only", &path], None)
        .lines()
        .map(str::to_owned)
        .collect()
}

#[test]
fn non_regular_mode_on_canonical_journal_path_is_repaired_even_with_legacy_folder() {
    let sandbox = crate::sandbox();
    let a = set_up(&sandbox);
    let own = a.replica_id();
    let legacy_folder = legacy_tree(&sandbox);
    let blob_sha = segment_blob(&sandbox, &own, 1);

    for (label, mode) in [
        ("executable", "100755"),
        ("symlink", "120000"),
        ("gitlink", "160000"),
    ] {
        let raw_machine = raw_tree_entry(mode, b"000001.jsonl", &blob_sha);
        let machine_tree = sandbox.literal_tree(&raw_machine);
        let events_rows =
            format!("040000 tree {machine_tree}\t{own}\n040000 tree {legacy_folder}\tlegacy-box\n");
        let events_tree = sandbox.origin_tree(&events_rows);
        repair_events(&sandbox, &a, &events_tree, label);
        let listed = sandbox.origin_plumbing(
            &["ls-tree", &format!("refs/beads/journal:events/{own}")],
            None,
        );
        assert!(
            listed.starts_with(&format!("100644 blob {blob_sha}\t000001.jsonl")),
            "{label}: {listed}"
        );
        let fresh = Machine::new(&sandbox, &format!("fresh-{label}")).synced();
        assert_eq!(
            issue_titles(&fresh),
            BTreeSet::from(["published".to_owned()]),
            "{label}"
        );
    }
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

    let blob_one = segment_blob(&sandbox, &own, 1);
    let blob_two = segment_blob(&sandbox, &own, 2);
    let tree_one = sandbox.origin_tree(&format!("100644 blob {blob_one}\t000001.jsonl\n"));
    let tree_two = sandbox.origin_tree(&format!("100644 blob {blob_two}\t000002.jsonl\n"));
    let raw_events = [
        raw_tree_entry("40000", own.as_bytes(), &tree_one),
        raw_tree_entry("40000", own.as_bytes(), &tree_two),
    ]
    .concat();
    let dup_events = sandbox.literal_tree(&raw_events);
    repair_events(&sandbox, &a, &dup_events, "duplicate replica directories");
    let events_listing = sandbox.origin_plumbing(
        &["ls-tree", "--name-only", "refs/beads/journal:events"],
        None,
    );
    assert_eq!(events_listing.lines().collect::<Vec<_>>(), [own.as_str()]);
    let fresh = Machine::new(&sandbox, "fresh-after-dup").synced();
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
    let unsorted_machine = sandbox.literal_tree(&raw_unsorted);
    let unsorted_events = sandbox.origin_tree(&format!("040000 tree {unsorted_machine}\t{own}\n"));
    repair_events(&sandbox, &a, &unsorted_events, "unsorted tree entries");
    let machine_entries = replica_entries(&sandbox, &own);
    assert_eq!(machine_entries, ["000001.jsonl", "000002.jsonl"]);
}

#[test]
fn non_canonical_directory_mode_and_manifest_in_remote_tree_are_repaired_on_sync() {
    let sandbox = crate::sandbox();
    let a = set_up(&sandbox);
    let own = a.replica_id();
    let tip = sandbox.journal_tip();
    let good_machine =
        sandbox.origin_plumbing(&["rev-parse", &format!("{tip}:events/{own}")], None);
    let legacy_folder = legacy_tree(&sandbox);
    for (label, mode) in [("dir-40755", "40755"), ("zero-padded-040000", "040000")] {
        let raw_mode_events = [
            raw_tree_entry_literal(mode, own.as_bytes(), &good_machine),
            raw_tree_entry("40000", b"legacy-box", &legacy_folder),
        ]
        .concat();
        let bad_mode_events = sandbox.literal_tree(&raw_mode_events);
        repair_events(&sandbox, &a, &bad_mode_events, label);
        let events_mode = sandbox.origin_plumbing(&["ls-tree", "refs/beads/journal:events"], None);
        assert!(
            events_mode.starts_with(&format!("040000 tree {good_machine}\t{own}")),
            "{label}: {events_mode}"
        );
    }

    // A differently serialized manifest (missing trailing newline) alongside a legacy folder must be repaired.
    let events_rows =
        format!("040000 tree {good_machine}\t{own}\n040000 tree {legacy_folder}\tlegacy-box\n");
    let events_tree = sandbox.origin_tree(&events_rows);
    let manifest_text = sandbox.origin_plumbing(
        &["cat-file", "blob", "refs/beads/journal:manifest.json"],
        None,
    );
    let uncanonical_manifest = sandbox.origin_blob(manifest_text.trim_end().as_bytes());
    let top_rows = format!(
        "040000 tree {events_tree}\tevents\n100644 blob {uncanonical_manifest}\tmanifest.json\n"
    );
    let top_tree = sandbox.origin_tree(&top_rows);
    let current_tip = sandbox.journal_tip();
    let bad_manifest_tip =
        publish_root_tree_on(&sandbox, "refs/beads/journal", &current_tip, &top_tree);
    a.bead(["sync"]);
    let fixed_manifest_tip = sandbox.journal_tip();
    assert_ne!(
        fixed_manifest_tip, bad_manifest_tip,
        "sync must repair non-canonical manifest bytes"
    );
    let repaired_manifest =
        sandbox.origin_plumbing(&["rev-parse", "refs/beads/journal:manifest.json"], None);
    assert_ne!(repaired_manifest, uncanonical_manifest);
}

#[track_caller]
fn repair_reserved_paths(sandbox: &Sandbox, machine: &Machine, inside: &str, beside: &str) {
    let own = machine.replica_id();
    let legacy = legacy_tree(sandbox);
    let first = segment_blob(sandbox, &own, 1);
    let replica = sandbox.origin_tree(&format!("100644 blob {first}\t000001.jsonl\n{inside}"));
    let events = sandbox.origin_tree(&format!(
        "040000 tree {replica}\t{own}\n{beside}040000 tree {legacy}\tlegacy-box\n"
    ));
    repair_events(sandbox, machine, &events, "reserved journal paths");
    assert_eq!(replica_entries(sandbox, &own), ["000001.jsonl"]);
}

#[test]
fn directory_occupying_segment_path_is_repaired_on_sync() {
    let sandbox = crate::sandbox();
    let a = set_up(&sandbox);
    let empty_tree = sandbox.origin_tree("");
    let directory = format!("040000 tree {empty_tree}\t000002.jsonl\n");
    repair_reserved_paths(&sandbox, &a, &directory, "");
}

#[test]
fn blob_occupying_reserved_journal_directory_is_repaired_on_sync() {
    let sandbox = crate::sandbox();
    let a = set_up(&sandbox);
    let blob = sandbox.origin_blob(b"not a dir\n");
    let claims = format!("100644 blob {blob}\tclaims\n");
    let replica = format!("100644 blob {blob}\t0000bb02\n");
    repair_reserved_paths(&sandbox, &a, &claims, &replica);
}

#[test]
fn non_peelable_tag_as_journal_blob_reports_remote_damaged_in_both_readers() {
    let sandbox = crate::sandbox();
    let existing = set_up(&sandbox);
    let tip = sandbox.journal_tip();
    let tag_body = format!(
        "object {tip}\ntype commit\ntag commit-tag\ntagger bead <bead@localhost> 0 +0000\n\nnot a blob\n"
    );
    let tag = plant_segment_tag(&sandbox, &existing, &tip, b"0000ab03", &tag_body, None);
    assert_sync_error_in_both_readers(
        &sandbox,
        &existing,
        "wrong-type-tag-commit-blob",
        "REMOTE_DAMAGED",
        &format!("references tag object {tag} as a blob"),
    );
}

#[test]
fn oversized_commit_and_tag_tips_fail_as_git_error_in_both_readers() {
    let sandbox = crate::sandbox();
    let existing = set_up(&sandbox);
    let tip = sandbox.journal_tip();
    let root_tree = sandbox.origin_plumbing(&["rev-parse", &format!("{tip}^{{tree}}")], None);
    let payload = "x".repeat(4 * 1024 * 1024 + 1024);

    let big_commit = sandbox.origin_plumbing(
        &["commit-tree", &root_tree, "-p", &tip, "-F", "-"],
        Some(payload.as_bytes()),
    );
    let big_tag_body = format!(
        "object {tip}\ntype commit\ntag oversized\ntagger bead <bead@localhost> 0 +0000\n\n{payload}\n"
    );
    let big_tag = sandbox.origin_plumbing(&["mktag"], Some(big_tag_body.as_bytes()));

    let mut current = tip;
    for (label, target) in [
        ("oversized-commit", big_commit.as_str()),
        ("oversized-tag", big_tag.as_str()),
    ] {
        sandbox.origin_plumbing(
            &["update-ref", "refs/beads/journal", target, &current],
            None,
        );
        current = target.to_owned();
        assert_sync_error_in_both_readers(
            &sandbox,
            &existing,
            label,
            "GIT_ERROR",
            "exceeds the maximum tree listing size",
        );
    }
}
