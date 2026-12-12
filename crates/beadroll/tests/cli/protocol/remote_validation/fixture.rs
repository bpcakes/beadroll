use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

use beadroll_test_support::{
    Json, Machine, Run, Sandbox, code, executable, git_command, git_on_path, json, json_line,
    parse_json, shell_quoted,
};

pub(super) const PLANTED_ATTEMPT_ID: &str = "019a5555-5555-7000-8000-000000000002";

#[derive(Clone, Copy)]
pub(super) enum TreePlacement {
    UnderEvents,
    AtRoot,
}

pub(super) fn set_up(sandbox: &Sandbox) -> Machine {
    crate::fixtures::published_issue(sandbox, Machine::new, "u05-a", "ex", "published").0
}

pub(super) fn first_issue(machine: &Machine) -> String {
    let listed = machine.bead(["list", "--all"]).expect("a list of issues");
    beadroll_test_support::json_id(&listed["issues"][0])
}

pub(super) fn error_message(run: &Run) -> String {
    parse_json(&run.stderr).expect("a JSON error")["error"]["message"]
        .as_str()
        .expect("an error message")
        .to_owned()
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
        sandbox.origin_blob(segment.as_bytes()),
        sandbox.origin_blob(attempt.as_bytes()),
    )
}

pub(super) fn planted_machine_tree(
    sandbox: &Sandbox,
    segment_blob: &str,
    attempt_blob: &str,
) -> String {
    let claim_entry = format!("100644 blob {attempt_blob}\t{PLANTED_ATTEMPT_ID}.json\n");
    let claims = sandbox.origin_tree(&claim_entry);
    let machine_entries =
        format!("100644 blob {segment_blob}\t000001.jsonl\n040000 tree {claims}\tclaims\n");
    sandbox.origin_tree(&machine_entries)
}

pub(super) fn publish_root_tree_on(
    sandbox: &Sandbox,
    ref_name: &str,
    tip: &str,
    tree: &str,
) -> String {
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
    let tree = sandbox.origin_tree(&root_entries);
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

pub(super) fn plant_raw_tree_entry_on(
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
            let events = sandbox.literal_tree(&raw);
            publish_events_tree_on(sandbox, ref_name, &tip, &events)
        }
        TreePlacement::AtRoot => {
            append_ls_tree_entries(sandbox, &format!("{base_tip}^{{tree}}"), &mut raw);
            let root = sandbox.literal_tree(&raw);
            publish_root_tree_on(sandbox, ref_name, &tip, &root)
        }
    }
}

pub(super) fn plant_named_machine_folder(sandbox: &Sandbox, name: &[u8], folder: &str) -> String {
    let tip = sandbox.journal_tip();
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

pub(super) fn refuse_kept_reader(sandbox: &Sandbox, name: &str, log: &Path) -> std::ffi::OsString {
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

pub(super) fn assert_journal_layout(
    machine: &Machine,
    expected_folders: &BTreeSet<Vec<u8>>,
    label: &str,
) {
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
    assert_journal_layout(machine, expected_folders, label);
    assert_eq!(issue_titles(machine), *expected_titles, "{label}");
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

pub(super) fn seed_sync_repo_objects(
    sandbox: &Sandbox,
    machine: &Machine,
    oids: &[&str],
    commit: &str,
) {
    let sync_git = machine.store().join("sync.git");
    for oid in oids {
        let (dir, file) = oid.split_at(2);
        let src = sandbox.origin().join("objects").join(dir).join(file);
        let dst_dir = sync_git.join("objects").join(dir);
        std::fs::create_dir_all(&dst_dir).unwrap();
        let dst = dst_dir.join(file);
        if !dst.exists() {
            std::fs::copy(&src, &dst).unwrap();
        }
    }
    let update = git_command()
        .args(["--git-dir"])
        .arg(&sync_git)
        .args(["update-ref", "refs/beads/fetched", commit])
        .status()
        .unwrap();
    assert!(update.success(), "pre-seeding sync.git ref failed");
}

pub(super) fn both_readers(sandbox: &Sandbox, label: &str, check: impl Fn(&str, Option<&OsStr>)) {
    check("kept", None);
    let name = format!("{label}-fallback");
    let log = sandbox.root().join(format!("{name}.log"));
    let shim = refuse_kept_reader(sandbox, &name, &log);
    check("fallback", Some(&shim));
    assert_fallback_ran(&log, label);
}

pub(super) fn sync_with_reader(machine: &Machine, shim: Option<&OsStr>) -> Run {
    let mut command = machine.cmd(["sync", "--json"]);
    if let Some(path) = shim {
        command = command.env("PATH", path);
    }
    command.run()
}

pub(super) fn assert_no_damaged_repos(machine: &Machine, label: &str) {
    let info = machine.bead(["info"]).expect("info");
    let damaged = info.get("damaged_sync_repos").and_then(Json::as_array);
    assert_eq!(damaged.map_or(0, <[Json]>::len), 0, "{label}: {info:?}");
}

pub(super) fn assert_sync_error_in_both_readers(
    sandbox: &Sandbox,
    machine: &Machine,
    label: &str,
    expected_code: &str,
    expected_message: &str,
) {
    both_readers(sandbox, label, |suffix, path| {
        let run = sync_with_reader(machine, path);
        assert_eq!(
            code(&run),
            expected_code,
            "{label}-{suffix}: {}",
            run.stderr
        );
        let message = error_message(&run);
        assert!(
            message.contains(expected_message),
            "{label}-{suffix}: {message}"
        );
        assert_no_damaged_repos(machine, &format!("{label}-{suffix}"));
    });
}

pub(super) fn plant_segment_tag(
    sandbox: &Sandbox,
    machine: &Machine,
    tip: &str,
    replica: &[u8],
    tag_body: &str,
    target_blob: Option<&str>,
) -> String {
    let tag = sandbox.origin_plumbing(
        &["hash-object", "-t", "tag", "--literally", "-w", "--stdin"],
        Some(tag_body.as_bytes()),
    );
    let folder = sandbox.literal_tree(&raw_tree_entry("100644", b"000001.jsonl", &tag));
    let events = sandbox.literal_tree(&raw_tree_entry("40000", replica, &folder));
    let commit = publish_events_tree_on(sandbox, "refs/beads/journal", tip, &events);
    let root = sandbox.origin_plumbing(&["rev-parse", &format!("{commit}^{{tree}}")], None);
    let mut objects: Vec<&str> = target_blob.into_iter().collect();
    objects.extend([tag.as_str(), &folder, &events, &root, &commit]);
    seed_sync_repo_objects(sandbox, machine, &objects, &commit);
    tag
}
