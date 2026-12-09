use std::collections::BTreeSet;
use std::path::Path;

use beadroll_test_support::{Json, Machine, code};

use super::fixture::{
    Reader, TreePlacement, assert_fallback_ran, assert_remote_damaged_in_both_readers,
    error_message, folder_names, issue_titles, plant_raw_tree_entry_on, planted_blobs_for,
    planted_machine_tree, publish_events_tree_on, publish_root_tree_on, raw_tree_entry,
    raw_tree_entry_literal, refuse_kept_reader, seed_sync_repo_objects, set_up,
};

fn assert_unsafe_tree_refused(
    machine: &Machine,
    shim_path: Option<&std::ffi::OsStr>,
    damaged_tip: &str,
    want_folders: &BTreeSet<Vec<u8>>,
    want_titles: Option<&BTreeSet<String>>,
    desc: &str,
) {
    let mut cmd = machine.cmd(["sync", "--json"]);
    if let Some(path) = shim_path {
        cmd = cmd.env("PATH", path);
    }
    let run = cmd.run();
    assert!(!run.crashed(), "{desc}: {}", run.stderr);
    assert_eq!(code(&run), "REMOTE_DAMAGED", "{desc}: {}", run.stderr);
    let message = error_message(&run);
    assert!(
        message.contains(&format!(
            "git update-ref refs/beads/journal <clean-commit> {damaged_tip}"
        )),
        "{desc}: {message}"
    );
    assert!(
        message.contains(&format!(
            "git update-ref -d refs/beads/journal {damaged_tip}"
        )),
        "{desc}: {message}"
    );
    let info = machine.bead(["info"]).expect("info");
    let damaged = info.get("damaged_sync_repos").and_then(Json::as_array);
    assert_eq!(damaged.map_or(0, <[Json]>::len), 0, "{desc}: {info:?}");
    let store = machine.store();
    for forbidden in [
        store.join("000001.jsonl"),
        store.join("claims"),
        store.join("events").join("000001.jsonl"),
        store.join("events").join("claims"),
        store.join("events").join("ffffffff"),
    ] {
        assert!(
            !forbidden.exists(),
            "{desc}: {} was written",
            forbidden.display()
        );
    }
    assert_eq!(folder_names(&store.join("events")), *want_folders, "{desc}");
    if let Some(expected) = want_titles {
        assert_eq!(issue_titles(machine), *expected, "{desc}");
    }
}

#[test]
fn unsafe_remote_tree_entries_are_refused_in_both_readers() {
    let sandbox = crate::sandbox();
    let existing = set_up(&sandbox);
    let base_tip = sandbox.origin_plumbing(&["rev-parse", "refs/beads/journal"], None);
    let (segment_blob, attempt_blob) =
        planted_blobs_for(&sandbox, "ffffffff", "ex-planted", "planted");
    let planted_folder = planted_machine_tree(&sandbox, &segment_blob, &attempt_blob);
    let expected_folders = folder_names(&existing.store().join("events"));
    let expected_titles = BTreeSet::from(["published".to_owned()]);

    let cases: [(&str, TreePlacement, &str, &[u8], &str); 4] = [
        (
            "parent-dir",
            TreePlacement::UnderEvents,
            "40000",
            b"..",
            &planted_folder,
        ),
        (
            "dot-dir",
            TreePlacement::UnderEvents,
            "40000",
            b".",
            &planted_folder,
        ),
        (
            "slash-blob",
            TreePlacement::UnderEvents,
            "100644",
            b"../000001.jsonl",
            &segment_blob,
        ),
        (
            "root-slash-blob",
            TreePlacement::AtRoot,
            "100644",
            b"events/ffffffff/000001.jsonl",
            &segment_blob,
        ),
    ];
    for (label, placement, mode, name, oid) in cases {
        let damaged_tip = plant_raw_tree_entry_on(
            &sandbox,
            "refs/beads/journal",
            &base_tip,
            placement,
            mode,
            name,
            oid,
        );
        for reader in [Reader::Kept, Reader::Fallback] {
            let suffix = match reader {
                Reader::Kept => "kept",
                Reader::Fallback => "fallback",
            };
            let log = sandbox.root().join(format!("reader-{label}-{suffix}.log"));
            let shim_path = (matches!(reader, Reader::Fallback))
                .then(|| refuse_kept_reader(&sandbox, &format!("{label}-{suffix}"), &log));

            let fresh = Machine::new(&sandbox, &format!("fresh-{label}-{suffix}"));
            let empty_folders = BTreeSet::new();
            for (tag, machine, want_folders, want_titles) in [
                ("fresh", &fresh, &empty_folders, None),
                (
                    "existing",
                    &existing,
                    &expected_folders,
                    Some(&expected_titles),
                ),
            ] {
                assert_unsafe_tree_refused(
                    machine,
                    shim_path.as_deref(),
                    &damaged_tip,
                    want_folders,
                    want_titles,
                    &format!("{tag} {label} ({suffix})"),
                );
            }
            if matches!(reader, Reader::Fallback) {
                assert_fallback_ran(&log, label);
            }
        }
    }
}

fn copy_loose_objects(from_git_dir: &Path, to_git_dir: &Path) {
    let source = from_git_dir.join("objects");
    let dest = to_git_dir.join("objects");
    for entry in std::fs::read_dir(&source).expect("source objects") {
        let entry = entry.expect("an object dir entry");
        let name = entry.file_name();
        let Some(text) = name.to_str() else {
            continue;
        };
        if text.len() != 2 || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        let target_dir = dest.join(&name);
        std::fs::create_dir_all(&target_dir).expect("destination fanout dir");
        for object in std::fs::read_dir(entry.path()).expect("loose objects") {
            let object = object.expect("a loose object");
            let dst = target_dir.join(object.file_name());
            if !dst.exists() {
                std::fs::copy(object.path(), dst).expect("copied loose object");
            }
        }
    }
}

#[test]
fn empty_tree_entry_name_is_refused_in_both_readers() {
    let sandbox = crate::sandbox();
    let existing = set_up(&sandbox);
    let base_tip = sandbox.origin_plumbing(&["rev-parse", "refs/beads/journal"], None);
    let (segment_blob, _) = planted_blobs_for(&sandbox, "ffffffff", "ex-planted", "planted");
    let expected_folders = folder_names(&existing.store().join("events"));
    let expected_titles = BTreeSet::from(["published".to_owned()]);
    let damaged_tip = plant_raw_tree_entry_on(
        &sandbox,
        "refs/beads/journal",
        &base_tip,
        TreePlacement::UnderEvents,
        "100644",
        b"",
        &segment_blob,
    );
    let sync_git = existing.store().join("sync.git");
    copy_loose_objects(sandbox.origin(), &sync_git);
    let updated = beadroll_test_support::git_command()
        .arg("--git-dir")
        .arg(&sync_git)
        .args(["update-ref", "refs/beads/remote", &damaged_tip])
        .output()
        .expect("git update-ref");
    assert!(
        updated.status.success(),
        "{}",
        String::from_utf8_lossy(&updated.stderr)
    );

    for reader in [Reader::Kept, Reader::Fallback] {
        let suffix = match reader {
            Reader::Kept => "kept",
            Reader::Fallback => "fallback",
        };
        let log = sandbox.root().join(format!("reader-empty-{suffix}.log"));
        let shim_path = (matches!(reader, Reader::Fallback))
            .then(|| refuse_kept_reader(&sandbox, &format!("empty-{suffix}"), &log));
        assert_unsafe_tree_refused(
            &existing,
            shim_path.as_deref(),
            &damaged_tip,
            &expected_folders,
            Some(&expected_titles),
            &format!("empty-name ({suffix})"),
        );
        if matches!(reader, Reader::Fallback) {
            assert_fallback_ran(&log, "empty-name");
        }
    }
}

#[test]
fn unsafe_remote_tree_recovery_advice_shell_quotes_custom_ref() {
    let sandbox = crate::sandbox();
    let custom_ref = "refs/beads/team;ops";
    let a = Machine::new(&sandbox, "quoted-ref-a");
    std::fs::write(
        a.checkout().join(".beadroll.json"),
        format!("{{\"workspace\": \"quoted-ref-ws\", \"ref\": \"{custom_ref}\"}}\n"),
    )
    .unwrap();
    a.bead(["init", "--prefix", "ex"]);
    a.bead(["create", "published"]);
    a.bead(["sync"]);
    let base_tip = sandbox.origin_plumbing(&["rev-parse", custom_ref], None);
    let (segment_blob, attempt_blob) =
        planted_blobs_for(&sandbox, "ffffffff", "ex-planted", "planted");
    let planted_folder = planted_machine_tree(&sandbox, &segment_blob, &attempt_blob);
    let damaged_tip = plant_raw_tree_entry_on(
        &sandbox,
        custom_ref,
        &base_tip,
        TreePlacement::UnderEvents,
        "40000",
        b"..",
        &planted_folder,
    );
    let run = a.run(["sync", "--json"]);
    assert_eq!(code(&run), "REMOTE_DAMAGED", "{}", run.stderr);
    let message = error_message(&run);
    assert!(
        message.contains(&format!(
            "git update-ref '{custom_ref}' <clean-commit> {damaged_tip}"
        )),
        "{message}"
    );
    assert!(
        message.contains(&format!("git update-ref -d '{custom_ref}' {damaged_tip}")),
        "{message}"
    );
}

#[test]
fn deep_valid_unrelated_subtree_syncs_in_both_readers() {
    let sandbox = crate::sandbox();
    let existing = set_up(&sandbox);
    let tip = sandbox.origin_plumbing(&["rev-parse", "refs/beads/journal"], None);
    let leaf = sandbox.origin_plumbing(&["hash-object", "-w", "--stdin"], Some(b"deep\n"));
    let mut nested = sandbox.origin_plumbing(
        &["mktree"],
        Some(format!("100644 blob {leaf}\tleaf.txt\n").as_bytes()),
    );
    for _ in 0..300 {
        nested = sandbox.origin_plumbing(
            &["mktree"],
            Some(format!("040000 tree {nested}\td\n").as_bytes()),
        );
    }
    let events = sandbox.origin_plumbing(&["rev-parse", &format!("{tip}:events")], None);
    let manifest = sandbox.origin_plumbing(&["rev-parse", &format!("{tip}:manifest.json")], None);
    let root_rows = format!(
        "040000 tree {events}\tevents\n040000 tree {nested}\textra\n100644 blob {manifest}\tmanifest.json\n"
    );
    let root = sandbox.origin_plumbing(&["mktree"], Some(root_rows.as_bytes()));
    let deep_tip = publish_root_tree_on(&sandbox, "refs/beads/journal", &tip, &root);

    let expected_folders = folder_names(&existing.store().join("events"));
    let expected_titles = BTreeSet::from(["published".to_owned()]);
    for reader in [Reader::Kept, Reader::Fallback] {
        let suffix = match reader {
            Reader::Kept => "kept",
            Reader::Fallback => "fallback",
        };
        let log = sandbox.root().join(format!("reader-deep-{suffix}.log"));
        let shim_path = (matches!(reader, Reader::Fallback))
            .then(|| refuse_kept_reader(&sandbox, &format!("deep-{suffix}"), &log));
        let fresh = Machine::new(&sandbox, &format!("fresh-deep-{suffix}"));
        for machine in [&fresh, &existing] {
            let mut cmd = machine.cmd(["sync", "--json"]);
            if let Some(path) = &shim_path {
                cmd = cmd.env("PATH", path);
            }
            let run = cmd.run();
            assert_eq!(run.returncode(), 0, "deep ({suffix}): {}", run.stderr);
            assert_eq!(
                folder_names(&machine.store().join("events")),
                expected_folders
            );
            assert_eq!(issue_titles(machine), expected_titles);
        }
        if matches!(reader, Reader::Fallback) {
            assert_fallback_ran(&log, "deep");
        }
    }
    assert_eq!(
        sandbox.origin_plumbing(&["rev-parse", "refs/beads/journal"], None),
        deep_tip
    );
}

#[test]
fn shared_subtree_dag_hits_tree_size_limit_as_git_error_on_kept_and_fallback_readers() {
    let sandbox = crate::sandbox();
    set_up(&sandbox);
    let tip = sandbox.origin_plumbing(&["rev-parse", "refs/beads/journal"], None);
    let events = sandbox.origin_plumbing(&["rev-parse", &format!("{tip}:events")], None);
    let manifest = sandbox.origin_plumbing(&["rev-parse", &format!("{tip}:manifest.json")], None);

    let blob = sandbox.origin_plumbing(&["hash-object", "-w", "--stdin"], Some(b"leaf\n"));
    let mut dag = sandbox.origin_plumbing(
        &["mktree"],
        Some(format!("100644 blob {blob}\tleaf.txt\n").as_bytes()),
    );
    for _ in 0..22 {
        dag = sandbox.origin_plumbing(
            &["mktree"],
            Some(format!("040000 tree {dag}\ta\n040000 tree {dag}\tb\n").as_bytes()),
        );
    }
    let root_entries = format!(
        "040000 tree {events}\tevents\n040000 tree {dag}\textra\n100644 blob {manifest}\tmanifest.json\n"
    );
    let root_tree = sandbox.origin_plumbing(&["mktree"], Some(root_entries.as_bytes()));
    let _dag_tip = publish_root_tree_on(&sandbox, "refs/beads/journal", &tip, &root_tree);

    let kept = Machine::new(&sandbox, "dag-kept");
    let run = kept.run(["sync", "--json"]);
    assert!(!run.crashed(), "{}", run.stderr);
    assert_eq!(code(&run), "GIT_ERROR", "{}", run.stderr);
    assert!(
        run.stderr.contains("maximum tree listing size"),
        "{}",
        run.stderr
    );

    let fallback = Machine::new(&sandbox, "dag-fallback");
    let log = sandbox.root().join("dag-fallback.log");
    let path = refuse_kept_reader(&sandbox, "dag", &log);
    let run = fallback.cmd(["sync", "--json"]).env("PATH", &path).run();
    assert!(!run.crashed(), "{}", run.stderr);
    assert_eq!(code(&run), "GIT_ERROR", "{}", run.stderr);
    assert!(
        run.stderr.contains("maximum tree listing size"),
        "{}",
        run.stderr
    );
    assert!(log.exists(), "fallback reader should have been exercised");
}

#[test]
fn malformed_remote_tree_encoding_is_reported_distinctly_from_unsafe_entry_name() {
    let sandbox = crate::sandbox();
    let existing = set_up(&sandbox);
    let tip = sandbox.origin_plumbing(&["rev-parse", "refs/beads/journal"], None);
    let blob = sandbox.origin_plumbing(&["hash-object", "-w", "--stdin"], Some(b"x\n"));
    let raw_bad_mode = raw_tree_entry_literal("200000", b"000001.jsonl", &blob);
    let bad_machine = sandbox.origin_plumbing(
        &["hash-object", "-t", "tree", "--literally", "-w", "--stdin"],
        Some(&raw_bad_mode),
    );
    let bad_events = sandbox.origin_plumbing(
        &["mktree"],
        Some(format!("040000 tree {bad_machine}\t0000ab01\n").as_bytes()),
    );
    let _ = publish_events_tree_on(&sandbox, "refs/beads/journal", &tip, &bad_events);

    let failed = existing.run(["sync", "--json"]);
    assert_eq!(code(&failed), "REMOTE_DAMAGED", "{}", failed.stderr);
    let message = error_message(&failed);
    assert!(
        message.contains("malformed encoding that cannot be parsed"),
        "{message}"
    );
    assert!(!message.contains("unsafe entry name"), "{message}");
}

#[test]
fn directory_entry_pointing_to_blob_reports_remote_damaged_in_both_readers() {
    let sandbox = crate::sandbox();
    let existing = set_up(&sandbox);
    let tip = sandbox.origin_plumbing(&["rev-parse", "refs/beads/journal"], None);
    let blob = sandbox.origin_plumbing(&["hash-object", "-w", "--stdin"], Some(b"not a tree\n"));
    let raw_events = raw_tree_entry("40000", b"0000ab01", &blob);
    let bad_events = sandbox.origin_plumbing(
        &["hash-object", "-t", "tree", "--literally", "-w", "--stdin"],
        Some(&raw_events),
    );
    let commit = publish_events_tree_on(&sandbox, "refs/beads/journal", &tip, &bad_events);
    let root_tree = sandbox.origin_plumbing(&["rev-parse", &format!("{commit}^{{tree}}")], None);

    // Pre-seed sync.git with the malformed commit and its loose objects so `git fetch`
    // sees the tip locally and delivers it to the tree walker rather than failing on
    // origin's upload-pack.
    seed_sync_repo_objects(
        &sandbox,
        &existing,
        &[&blob, &bad_events, &root_tree, &commit],
        &commit,
    );
    assert_remote_damaged_in_both_readers(
        &sandbox,
        &existing,
        "wrong-type-blob",
        &format!("references blob object {blob} as a tree"),
    );
}

#[test]
fn peelable_wrong_kind_objects_report_remote_damaged_in_both_readers() {
    let sandbox = crate::sandbox();
    let existing = set_up(&sandbox);
    let tip = sandbox.origin_plumbing(&["rev-parse", "refs/beads/journal"], None);

    // 1. Directory entry pointing to a commit object (peelable by `git cat-file tree`).
    let raw_events = raw_tree_entry("40000", b"0000ab01", &tip);
    let commit_as_dir_events = sandbox.origin_plumbing(
        &["hash-object", "-t", "tree", "--literally", "-w", "--stdin"],
        Some(&raw_events),
    );
    let dir_commit =
        publish_events_tree_on(&sandbox, "refs/beads/journal", &tip, &commit_as_dir_events);
    let dir_root = sandbox.origin_plumbing(&["rev-parse", &format!("{dir_commit}^{{tree}}")], None);
    seed_sync_repo_objects(
        &sandbox,
        &existing,
        &[&commit_as_dir_events, &dir_root, &dir_commit],
        &dir_commit,
    );
    assert_remote_damaged_in_both_readers(
        &sandbox,
        &existing,
        "wrong-type-commit-dir",
        &format!("references commit object {tip} as a tree"),
    );

    // 2. File entry pointing to an annotated tag targeting a blob (peelable by `git cat-file blob`).
    let blob = sandbox.origin_plumbing(&["hash-object", "-w", "--stdin"], Some(b"{}\n"));
    let tag_body = format!(
        "object {blob}\ntype blob\ntag blob-tag\ntagger bead <bead@localhost> 0 +0000\n\npeelable\n"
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
        Some(&raw_tree_entry("40000", b"0000ab02", &machine_tree)),
    );
    let tag_commit =
        publish_events_tree_on(&sandbox, "refs/beads/journal", &dir_commit, &tag_events);
    let tag_root = sandbox.origin_plumbing(&["rev-parse", &format!("{tag_commit}^{{tree}}")], None);
    let tag_oids = [
        blob.as_str(),
        &tag,
        &machine_tree,
        &tag_events,
        &tag_root,
        &tag_commit,
    ];
    seed_sync_repo_objects(&sandbox, &existing, &tag_oids, &tag_commit);
    assert_remote_damaged_in_both_readers(
        &sandbox,
        &existing,
        "wrong-type-tag-blob",
        &format!("references tag object {tag} as a blob"),
    );
}
