use std::collections::BTreeSet;

use beadroll_test_support::{Json, Machine, code};

use super::fixture::{
    Reader, assert_fallback_ran, assert_remote_damaged_in_both_readers, error_message,
    issue_titles, planted_blobs_for, planted_machine_tree, publish_events_tree_on, raw_tree_entry,
    raw_tree_entry_literal, refuse_kept_reader, seed_sync_repo_objects, set_up,
};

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

#[test]
fn blob_occupying_reserved_journal_directory_is_repaired_on_sync() {
    let sandbox = crate::sandbox();
    let a = set_up(&sandbox);
    let own = a.replica_id();
    let (legacy_seg, legacy_att) =
        planted_blobs_for(&sandbox, "legacy-box", "ex-legacy", "legacy-only");
    let legacy_folder = planted_machine_tree(&sandbox, &legacy_seg, &legacy_att);
    let first_blob = sandbox.origin_plumbing(
        &[
            "rev-parse",
            &format!("refs/beads/journal:events/{own}/000001.jsonl"),
        ],
        None,
    );
    let stray_blob =
        sandbox.origin_plumbing(&["hash-object", "-w", "--stdin"], Some(b"not a dir\n"));
    let blob_claims_machine = sandbox.origin_plumbing(
        &["mktree"],
        Some(
            format!("100644 blob {first_blob}\t000001.jsonl\n100644 blob {stray_blob}\tclaims\n")
                .as_bytes(),
        ),
    );
    let blob_dir_events = sandbox.origin_plumbing(
        &["mktree"],
        Some(
            format!(
                "040000 tree {blob_claims_machine}\t{own}\n100644 blob {stray_blob}\t0000bb02\n\
                 040000 tree {legacy_folder}\tlegacy-box\n"
            )
            .as_bytes(),
        ),
    );
    let current_tip = sandbox.origin_plumbing(&["rev-parse", "refs/beads/journal"], None);
    let blob_dir_tip = publish_events_tree_on(
        &sandbox,
        "refs/beads/journal",
        &current_tip,
        &blob_dir_events,
    );
    a.bead(["sync"]);
    let fixed_blob_dir_tip = sandbox.origin_plumbing(&["rev-parse", "refs/beads/journal"], None);
    assert_ne!(
        fixed_blob_dir_tip, blob_dir_tip,
        "sync must repair blobs occupying reserved journal directories"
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

#[test]
fn non_peelable_tag_as_journal_blob_reports_remote_damaged_in_both_readers() {
    let sandbox = crate::sandbox();
    let existing = set_up(&sandbox);
    let tip = sandbox.origin_plumbing(&["rev-parse", "refs/beads/journal"], None);
    let tag_body = format!(
        "object {tip}\ntype commit\ntag commit-tag\ntagger bead <bead@localhost> 0 +0000\n\nnot a blob\n"
    );
    let tag = sandbox.origin_plumbing(
        &["hash-object", "-t", "tag", "--literally", "-w", "--stdin"],
        Some(tag_body.as_bytes()),
    );
    let machine_tree = sandbox.origin_plumbing(
        &["hash-object", "-t", "tree", "--literally", "-w", "--stdin"],
        Some(&raw_tree_entry("100644", b"000001.jsonl", &tag)),
    );
    let tag_events = sandbox.origin_plumbing(
        &["hash-object", "-t", "tree", "--literally", "-w", "--stdin"],
        Some(&raw_tree_entry("40000", b"0000ab03", &machine_tree)),
    );
    let tag_commit = publish_events_tree_on(&sandbox, "refs/beads/journal", &tip, &tag_events);
    let tag_root = sandbox.origin_plumbing(&["rev-parse", &format!("{tag_commit}^{{tree}}")], None);
    seed_sync_repo_objects(
        &sandbox,
        &existing,
        &[&tag, &machine_tree, &tag_events, &tag_root, &tag_commit],
        &tag_commit,
    );
    assert_remote_damaged_in_both_readers(
        &sandbox,
        &existing,
        "wrong-type-tag-commit-blob",
        &format!("references tag object {tag} as a blob"),
    );
}

#[test]
fn oversized_commit_and_tag_tips_fail_as_git_error_in_both_readers() {
    let sandbox = crate::sandbox();
    let existing = set_up(&sandbox);
    let tip = sandbox.origin_plumbing(&["rev-parse", "refs/beads/journal"], None);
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
        for reader in [Reader::Kept, Reader::Fallback] {
            let suffix = match reader {
                Reader::Kept => "kept",
                Reader::Fallback => "fallback",
            };
            let log = sandbox.root().join(format!("{label}-{suffix}.log"));
            let shim = (matches!(reader, Reader::Fallback))
                .then(|| refuse_kept_reader(&sandbox, &format!("{label}-{suffix}"), &log));
            let mut cmd = existing.cmd(["sync", "--json"]);
            if let Some(path) = &shim {
                cmd = cmd.env("PATH", path);
            }
            let run = cmd.run();
            assert_eq!(code(&run), "GIT_ERROR", "{label}-{suffix}: {}", run.stderr);
            let message = error_message(&run);
            assert!(
                message.contains("exceeds the maximum tree listing size"),
                "{label}-{suffix}: {message}"
            );
            let info = existing.bead(["info"]).expect("info");
            let damaged = info.get("damaged_sync_repos").and_then(Json::as_array);
            assert_eq!(
                damaged.map_or(0, <[Json]>::len),
                0,
                "{label}-{suffix}: {info:?}"
            );
            if matches!(reader, Reader::Fallback) {
                assert_fallback_ran(&log, label);
            }
        }
    }
}
