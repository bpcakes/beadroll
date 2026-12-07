use std::collections::BTreeSet;
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

use beadroll_test_support::{
    Json, Machine, Sandbox, code, executable, git_on_path, json, json_line, parse_json,
    shell_quoted,
};

use super::set_up;

pub(super) const PLANTED_ATTEMPT_ID: &str = "019a5555-5555-7000-8000-000000000002";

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

pub(super) fn planted_lines_for(replica: &str, key: &str, title: &str) -> (String, String) {
    let created = json!({
        "v": 1,
        "id": "019a5555-5555-7000-8000-000000000001",
        "replica": replica,
        "deps": [],
        "actor": {"agent": "test"},
        "op": "create",
        "issue": "019a5555-5555-7000-8000-000000000001",
        "data": {"key": key, "fields": {"title": title}},
    });
    let claimed = json!({
        "v": 1,
        "id": PLANTED_ATTEMPT_ID,
        "replica": replica,
        "deps": ["019a5555-5555-7000-8000-000000000001"],
        "actor": {"agent": "test"},
        "op": "claim",
        "issue": "019a5555-5555-7000-8000-000000000001",
        "data": {"mode": "online"},
    });
    (json_line(&created) + "\n", json_line(&claimed) + "\n")
}

pub(super) fn planted_blobs_for(
    sandbox: &Sandbox,
    replica: &str,
    key: &str,
    title: &str,
) -> (String, String) {
    let (segment, attempt) = planted_lines_for(replica, key, title);
    (
        sandbox.origin_plumbing(&["hash-object", "-w", "--stdin"], Some(segment.as_bytes())),
        sandbox.origin_plumbing(&["hash-object", "-w", "--stdin"], Some(attempt.as_bytes())),
    )
}

pub(super) fn planted_machine_tree(
    sandbox: &Sandbox,
    segment_blob: &str,
    attempt_blob: &str,
) -> String {
    let claim_entry = format!("100644 blob {attempt_blob}\t{PLANTED_ATTEMPT_ID}.json\n");
    let claims = sandbox.origin_plumbing(&["mktree"], Some(claim_entry.as_bytes()));
    let machine_entries =
        format!("100644 blob {segment_blob}\t000001.jsonl\n040000 tree {claims}\tclaims\n");
    sandbox.origin_plumbing(&["mktree"], Some(machine_entries.as_bytes()))
}

fn publish_root_tree_on(sandbox: &Sandbox, ref_name: &str, tip: &str, tree: &str) -> String {
    let commit = sandbox.origin_plumbing(
        &["commit-tree", tree, "-p", tip, "-m", "planted remote tree"],
        None,
    );
    sandbox.origin_plumbing(&["update-ref", ref_name, &commit, tip], None);
    commit
}

pub(super) fn publish_events_tree_on(
    sandbox: &Sandbox,
    ref_name: &str,
    tip: &str,
    events: &str,
) -> String {
    let manifest = sandbox.origin_plumbing(&["rev-parse", &format!("{tip}:manifest.json")], None);
    let root_entries =
        format!("040000 tree {events}\tevents\n100644 blob {manifest}\tmanifest.json\n");
    let tree = sandbox.origin_plumbing(&["mktree"], Some(root_entries.as_bytes()));
    publish_root_tree_on(sandbox, ref_name, tip, &tree)
}

fn raw_oid(hex: &str) -> Vec<u8> {
    (0..hex.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&hex[at..at + 2], 16).expect("a hex object id"))
        .collect()
}

pub(super) fn raw_tree_entry(mode: &str, name: &[u8], oid: &str) -> Vec<u8> {
    raw_tree_entry_literal(mode.trim_start_matches('0'), name, oid)
}

pub(super) fn raw_tree_entry_literal(mode: &str, name: &[u8], oid: &str) -> Vec<u8> {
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

fn plant_raw_tree_entry_on(
    sandbox: &Sandbox,
    ref_name: &str,
    base_tip: &str,
    placement: TreePlacement,
    mode: &str,
    name: &[u8],
    oid: &str,
) -> String {
    let tip = sandbox.origin_plumbing(&["rev-parse", ref_name], None);
    let mut raw = raw_tree_entry(mode, name, oid);
    match placement {
        TreePlacement::UnderEvents => {
            append_ls_tree_entries(sandbox, &format!("{base_tip}:events"), &mut raw);
            let events = sandbox.origin_plumbing(
                &["hash-object", "-t", "tree", "--literally", "-w", "--stdin"],
                Some(&raw),
            );
            publish_events_tree_on(sandbox, ref_name, &tip, &events)
        }
        TreePlacement::AtRoot => {
            append_ls_tree_entries(sandbox, &format!("{base_tip}^{{tree}}"), &mut raw);
            let root = sandbox.origin_plumbing(
                &["hash-object", "-t", "tree", "--literally", "-w", "--stdin"],
                Some(&raw),
            );
            publish_root_tree_on(sandbox, ref_name, &tip, &root)
        }
    }
}

pub(super) fn plant_named_machine_folder(sandbox: &Sandbox, name: &[u8], folder: &str) -> String {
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
    publish_events_tree_on(sandbox, "refs/beads/journal", &tip, &events)
}

pub(super) fn issue_titles(machine: &Machine) -> BTreeSet<String> {
    let listed = machine.bead(["list", "--all", "--limit", "0"]).unwrap();
    listed["issues"]
        .as_array()
        .expect("a list of issues")
        .iter()
        .map(|issue| issue["title"].as_str().expect("a title").to_owned())
        .collect()
}

pub(super) fn folder_names(dir: &Path) -> BTreeSet<Vec<u8>> {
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

pub(super) fn assert_clean_sync(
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
    let message = parse_json(&run.stderr).expect("a JSON error")["error"]["message"]
        .as_str()
        .expect("an error message")
        .to_owned();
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

fn assert_fallback_ran(log: &Path, label: &str) {
    let reads = std::fs::read_to_string(log).expect("the shim log");
    assert!(
        reads
            .lines()
            .any(|line| line == "refused cat-file --batch-command"),
        "{label}: {reads}"
    );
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
    let message = parse_json(&run.stderr).expect("a JSON error")["error"]["message"]
        .as_str()
        .expect("an error message")
        .to_owned();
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
    let message = parse_json(&failed.stderr).expect("a JSON error")["error"]["message"]
        .as_str()
        .expect("an error message")
        .to_owned();
    assert!(
        message.contains("malformed encoding that cannot be parsed"),
        "{message}"
    );
    assert!(!message.contains("unsafe entry name"), "{message}");
}
