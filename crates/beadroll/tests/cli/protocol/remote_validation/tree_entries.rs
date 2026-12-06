use std::collections::BTreeSet;
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

use beadroll_test_support::{
    Json, Machine, Sandbox, code, executable, git_on_path, json, json_line, parse_json,
    shell_quoted,
};

use super::set_up;

const PLANTED_ATTEMPT_ID: &str = "019a5555-5555-7000-8000-000000000002";

#[derive(Clone, Copy)]
enum Reader {
    Kept,
    Fallback,
}

#[derive(Clone, Copy)]
enum TreePlacement {
    UnderEvents,
    AtRoot,
}

fn planted_lines() -> (String, String) {
    let created = json!({
        "v": 1,
        "id": "019a5555-5555-7000-8000-000000000001",
        "replica": "ffffffff",
        "deps": [],
        "actor": {"agent": "test"},
        "op": "create",
        "issue": "019a5555-5555-7000-8000-000000000001",
        "data": {"key": "ex-planted", "fields": {"title": "planted"}},
    });
    let claimed = json!({
        "v": 1,
        "id": PLANTED_ATTEMPT_ID,
        "replica": "ffffffff",
        "deps": ["019a5555-5555-7000-8000-000000000001"],
        "actor": {"agent": "test"},
        "op": "claim",
        "issue": "019a5555-5555-7000-8000-000000000001",
        "data": {"mode": "online"},
    });
    (json_line(&created) + "\n", json_line(&claimed) + "\n")
}

fn planted_blobs(sandbox: &Sandbox) -> (String, String) {
    let (segment, attempt) = planted_lines();
    (
        sandbox.origin_plumbing(&["hash-object", "-w", "--stdin"], Some(segment.as_bytes())),
        sandbox.origin_plumbing(&["hash-object", "-w", "--stdin"], Some(attempt.as_bytes())),
    )
}

fn planted_machine_tree(sandbox: &Sandbox, segment_blob: &str, attempt_blob: &str) -> String {
    let claim_entry = format!("100644 blob {attempt_blob}\t{PLANTED_ATTEMPT_ID}.json\n");
    let claims = sandbox.origin_plumbing(&["mktree"], Some(claim_entry.as_bytes()));
    let machine_entries =
        format!("100644 blob {segment_blob}\t000001.jsonl\n040000 tree {claims}\tclaims\n");
    sandbox.origin_plumbing(&["mktree"], Some(machine_entries.as_bytes()))
}

fn publish_root_tree(sandbox: &Sandbox, tip: &str, tree: &str) {
    let commit = sandbox.origin_plumbing(
        &["commit-tree", tree, "-p", tip, "-m", "planted remote tree"],
        None,
    );
    sandbox.origin_plumbing(&["update-ref", "refs/beads/journal", &commit, tip], None);
}

fn publish_events_tree(sandbox: &Sandbox, tip: &str, events: &str) {
    let manifest = sandbox.origin_plumbing(&["rev-parse", &format!("{tip}:manifest.json")], None);
    let root_entries =
        format!("040000 tree {events}\tevents\n100644 blob {manifest}\tmanifest.json\n");
    let tree = sandbox.origin_plumbing(&["mktree"], Some(root_entries.as_bytes()));
    publish_root_tree(sandbox, tip, &tree);
}

fn raw_oid(hex: &str) -> Vec<u8> {
    (0..hex.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&hex[at..at + 2], 16).expect("a hex object id"))
        .collect()
}

fn raw_tree_entry(mode: &str, name: &[u8], oid: &str) -> Vec<u8> {
    let mode = mode.trim_start_matches('0');
    [mode.as_bytes(), b" ", name, b"\0", &raw_oid(oid)].concat()
}

fn append_ls_tree_entries(sandbox: &Sandbox, rev: &str, raw: &mut Vec<u8>) {
    let existing = sandbox.origin_plumbing(&["ls-tree", rev], None);
    for line in existing.lines() {
        let (meta, entry_name) = line.split_once('\t').expect("an ls-tree row");
        let mut fields = meta.split_whitespace();
        let entry_mode = fields.next().expect("a mode");
        let _kind = fields.next().expect("a kind");
        let entry_oid = fields.next().expect("an oid");
        raw.extend_from_slice(&raw_tree_entry(
            entry_mode,
            entry_name.as_bytes(),
            entry_oid,
        ));
    }
}

fn plant_raw_tree_entry(
    sandbox: &Sandbox,
    base_tip: &str,
    placement: TreePlacement,
    mode: &str,
    name: &[u8],
    oid: &str,
) {
    let tip = sandbox.origin_plumbing(&["rev-parse", "refs/beads/journal"], None);
    let mut raw = raw_tree_entry(mode, name, oid);
    match placement {
        TreePlacement::UnderEvents => {
            append_ls_tree_entries(sandbox, &format!("{base_tip}:events"), &mut raw);
            let events = sandbox.origin_plumbing(
                &["hash-object", "-t", "tree", "--literally", "-w", "--stdin"],
                Some(&raw),
            );
            publish_events_tree(sandbox, &tip, &events);
        }
        TreePlacement::AtRoot => {
            append_ls_tree_entries(sandbox, &format!("{base_tip}^{{tree}}"), &mut raw);
            let root = sandbox.origin_plumbing(
                &["hash-object", "-t", "tree", "--literally", "-w", "--stdin"],
                Some(&raw),
            );
            publish_root_tree(sandbox, &tip, &root);
        }
    }
}

fn plant_named_machine_folder(sandbox: &Sandbox, name: &[u8], folder: &str) {
    let tip = sandbox.origin_plumbing(&["rev-parse", "refs/beads/journal"], None);
    let existing = sandbox.origin_plumbing(&["ls-tree", &format!("{tip}:events")], None);
    let mut listing = Vec::new();
    for line in existing.lines() {
        listing.extend_from_slice(line.as_bytes());
        listing.push(0);
    }
    listing.extend_from_slice(format!("040000 tree {folder}\t").as_bytes());
    listing.extend_from_slice(name);
    listing.push(0);
    let events = sandbox.origin_plumbing(&["mktree", "-z"], Some(&listing));
    publish_events_tree(sandbox, &tip, &events);
}

fn issue_titles(machine: &Machine) -> BTreeSet<String> {
    let listed = machine.bead(["list", "--all", "--limit", "0"]).unwrap();
    listed["issues"]
        .as_array()
        .expect("a list of issues")
        .iter()
        .map(|issue| issue["title"].as_str().expect("a title").to_owned())
        .collect()
}

fn folder_names(dir: &Path) -> BTreeSet<Vec<u8>> {
    if !dir.exists() {
        return BTreeSet::new();
    }
    std::fs::read_dir(dir)
        .expect("the events folder")
        .map(|entry| {
            entry
                .expect("a directory entry")
                .file_name()
                .as_bytes()
                .to_vec()
        })
        .collect()
}

fn refuse_kept_reader(sandbox: &Sandbox, name: &str, log: &Path) -> std::ffi::OsString {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let git = git_on_path();
    let shims = sandbox.root().join(format!("refusing-reader-{name}"));
    std::fs::create_dir(&shims).unwrap();
    let script = format!(
        "#!/bin/sh\nif [ \"$1\" = cat-file ] && [ \"$2\" = --batch-command ]; then\n\
         echo 'refused cat-file --batch-command' >> {log}\nexit 1\nfi\n\
         exec {git} \"$@\"\n",
        log = shell_quoted(log),
        git = shell_quoted(git),
    );
    executable(shims.join("git"), script);
    std::env::join_paths(std::iter::once(shims).chain(std::env::split_paths(&path))).unwrap()
}

fn assert_clean_sync(
    machine: &Machine,
    expected_folders: &BTreeSet<Vec<u8>>,
    expected_titles: &BTreeSet<String>,
    label: &str,
) {
    let run = machine.run(["sync", "--json"]);
    assert!(!run.crashed(), "{label}: {}", run.stderr);
    assert_eq!(run.returncode(), 0, "{label}: {}", run.stderr);
    let synced = parse_json(&run.stdout).expect("a sync record");
    assert!(
        synced.get("sync_repo_rebuilt").is_none(),
        "{label}: {synced:?}"
    );
    let store = machine.store();
    for forbidden in [
        store.join("000001.jsonl"),
        store.join("claims"),
        store.join("events").join("000001.jsonl"),
        store.join("events").join("claims"),
    ] {
        assert!(
            !forbidden.exists(),
            "{label}: {} was written",
            forbidden.display()
        );
    }
    assert_eq!(
        folder_names(&store.join("events")),
        *expected_folders,
        "{label}"
    );
    assert_eq!(issue_titles(machine), *expected_titles, "{label}");
}

#[test]
fn unsafe_remote_tree_entries_are_refused_in_both_readers() {
    let sandbox = crate::sandbox();
    let existing = set_up(&sandbox);
    let base_tip = sandbox.origin_plumbing(&["rev-parse", "refs/beads/journal"], None);
    let (segment_blob, attempt_blob) = planted_blobs(&sandbox);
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
        plant_raw_tree_entry(&sandbox, &base_tip, placement, mode, name, oid);
        for reader in [Reader::Kept, Reader::Fallback] {
            let suffix = match reader {
                Reader::Kept => "kept",
                Reader::Fallback => "fallback",
            };
            let log = sandbox.root().join(format!("reader-{label}-{suffix}.log"));
            let shim_path = (matches!(reader, Reader::Fallback))
                .then(|| refuse_kept_reader(&sandbox, &format!("{label}-{suffix}"), &log));

            let fresh = Machine::new(&sandbox, &format!("fresh-{label}-{suffix}"));
            for (tag, machine, want_folders, check_issues) in [
                ("fresh", &fresh, BTreeSet::new(), false),
                ("existing", &existing, expected_folders.clone(), true),
            ] {
                let mut cmd = machine.cmd(["sync", "--json"]);
                if let Some(path) = &shim_path {
                    cmd = cmd.env("PATH", path);
                }
                let run = cmd.run();
                let desc = format!("{tag} {label} ({suffix})");
                assert!(!run.crashed(), "{desc}: {}", run.stderr);
                assert_eq!(code(&run), "REMOTE_DAMAGED", "{desc}: {}", run.stderr);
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
                assert_eq!(folder_names(&store.join("events")), want_folders, "{desc}");
                if check_issues {
                    assert_eq!(issue_titles(machine), expected_titles, "{desc}");
                }
            }
            if matches!(reader, Reader::Fallback) {
                let reads = std::fs::read_to_string(&log).expect("the shim log");
                assert!(
                    reads
                        .lines()
                        .any(|line| line == "refused cat-file --batch-command"),
                    "{label}: {reads}"
                );
            }
        }
    }
}

#[test]
fn non_replica_machine_folders_in_the_remote_tree_are_ignored_and_do_not_break_sync() {
    let sandbox = crate::sandbox();
    let existing = set_up(&sandbox);
    let (segment_blob, attempt_blob) = planted_blobs(&sandbox);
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
        plant_named_machine_folder(&sandbox, name, &planted_folder);
        let fresh = Machine::new(&sandbox, &format!("fresh-{label}"));
        assert_clean_sync(
            &fresh,
            &expected_folders,
            &expected_titles,
            &format!("fresh {label}"),
        );

        plant_named_machine_folder(&sandbox, name, &planted_folder);
        assert_clean_sync(
            &existing,
            &expected_folders,
            &expected_titles,
            &format!("existing {label}"),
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
fn previously_imported_non_replica_folders_are_not_published_or_counted() {
    let sandbox = crate::sandbox();
    let a = set_up(&sandbox);
    let b = Machine::new(&sandbox, "clean-b");
    b.bead(["sync"]);

    let (segment, attempt) = planted_lines();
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
    std::fs::create_dir_all(legacy_attempt.parent().unwrap()).unwrap();
    std::fs::write(&legacy_segment, &segment).unwrap();
    std::fs::write(&legacy_attempt, &attempt).unwrap();
    std::fs::create_dir_all(newline_segment.parent().unwrap()).unwrap();
    std::fs::write(&newline_segment, &segment).unwrap();

    let info = a.bead(["info"]).unwrap();
    assert!(info.get("unpublished").is_none(), "{info:?}");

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

    assert_eq!(std::fs::read_to_string(&legacy_segment).unwrap(), segment);
    assert_eq!(std::fs::read_to_string(&legacy_attempt).unwrap(), attempt);
    assert_eq!(std::fs::read_to_string(&newline_segment).unwrap(), segment);

    a.bead(["create", "after"]);
    a.bead(["sync"]);
    b.bead(["sync"]);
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
