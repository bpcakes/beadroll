use std::collections::BTreeSet;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};

use beadroll_test_support::{Json, Machine, Sandbox, code, json, json_line, parse_json};

fn set_up(sandbox: &Sandbox) -> Machine {
    crate::fixtures::published_issue(sandbox, Machine::new, "u05-a", "ex", "published").0
}

fn publish_manifest(sandbox: &Sandbox, manifest: &[u8]) -> String {
    let tip = sandbox.origin_plumbing(&["rev-parse", "refs/beads/journal"], None);
    let events = sandbox.origin_plumbing(&["rev-parse", &format!("{tip}:events")], None);
    let blob = sandbox.origin_plumbing(&["hash-object", "-w", "--stdin"], Some(manifest));
    let entries = format!("040000 tree {events}\tevents\n100644 blob {blob}\tmanifest.json\n");
    let tree = sandbox.origin_plumbing(&["mktree"], Some(entries.as_bytes()));
    let message = "a manifest no bead wrote";
    let commit = sandbox.origin_plumbing(&["commit-tree", &tree, "-p", &tip, "-m", message], None);
    sandbox.origin_plumbing(&["update-ref", "refs/beads/journal", &commit, &tip], None);
    commit
}

fn entries(dir: &Path, wanted: impl Fn(&[u8]) -> bool) -> Vec<PathBuf> {
    let listing = std::fs::read_dir(dir)
        .unwrap_or_else(|error| panic!("cannot list {}: {error}", dir.display()));
    listing
        .map(|entry| entry.expect("a directory entry").path())
        .filter(|path| wanted(path.file_name().expect("a name").as_encoded_bytes()))
        .collect()
}

#[test]
fn a_manifest_that_only_equals_format_1_is_refused() {
    let sandbox = crate::sandbox();
    let a = set_up(&sandbox);
    let store = a.store();
    let workspace = store.file_name().expect("the store's name").to_str();
    let workspace = workspace.expect("a UTF-8 name");
    let cases = [
        ("true", "FORMAT_UNSUPPORTED"),
        ("1.0", "FORMAT_UNSUPPORTED"),
        (r#"1, "note": NaN"#, "MANIFEST_MISSING"),
    ];
    for (spelling, expected) in cases {
        let manifest = format!(r#"{{"format": {spelling}, "workspace": "{workspace}"}}"#) + "\n";
        let tip = publish_manifest(&sandbox, manifest.as_bytes());
        let synced = a.run(["sync", "--json"]);
        assert_eq!(code(&synced), expected, "format={spelling}");
        let now = sandbox.origin_plumbing(&["rev-parse", "refs/beads/journal"], None);
        assert_eq!(now, tip, "format={spelling}");
    }
}

#[test]
fn only_segments_numbered_in_ascii_digits_are_merged() {
    let sandbox = crate::sandbox();
    set_up(&sandbox);
    let tip = sandbox.origin_plumbing(&["rev-parse", "refs/beads/journal"], None);
    let planted = json!({
        "v": 1,
        "id": "019a5555-5555-7000-8000-000000000001",
        "replica": "ffffffff",
        "deps": [],
        "actor": {"agent": "test"},
        "op": "create",
        "issue": "019a5555-5555-7000-8000-000000000001",
        "data": {"key": "ex-planted", "fields": {"title": "planted"}},
    });
    let line = json_line(&planted) + "\n";
    let blob = sandbox.origin_plumbing(&["hash-object", "-w", "--stdin"], Some(line.as_bytes()));
    let name = "٠".repeat(5) + "١.jsonl";
    let entry = format!("100644 blob {blob}\t{name}\n");
    let folder = sandbox.origin_plumbing(&["mktree"], Some(entry.as_bytes()));
    let listing = sandbox.origin_plumbing(&["ls-tree", &format!("{tip}:events")], None);
    let entries = format!("{listing}\n040000 tree {folder}\tffffffff\n");
    let events = sandbox.origin_plumbing(&["mktree"], Some(entries.as_bytes()));
    let manifest = sandbox.origin_plumbing(&["rev-parse", &format!("{tip}:manifest.json")], None);
    let entries = format!("040000 tree {events}\tevents\n100644 blob {manifest}\tmanifest.json\n");
    let tree = sandbox.origin_plumbing(&["mktree"], Some(entries.as_bytes()));
    let message = "a segment no bead wrote";
    let commit = sandbox.origin_plumbing(&["commit-tree", &tree, "-p", &tip, "-m", message], None);
    sandbox.origin_plumbing(&["update-ref", "refs/beads/journal", &commit, &tip], None);
    let b = Machine::new(&sandbox, "u06-b");
    b.bead(["sync"]);
    let listed = b.bead(["list", "--all", "--limit", "0"]).unwrap();
    let issues = listed["issues"].as_array().expect("a list of issues");
    let titles: BTreeSet<&str> = issues
        .iter()
        .map(|issue| issue["title"].as_str().expect("a title"))
        .collect();
    assert_eq!(titles, BTreeSet::from(["published"]));
    let copied = b.store().join("events").join("ffffffff").join(&name);
    assert!(!copied.exists(), "{} was merged", copied.display());
}

#[test]
fn a_torn_tail_holding_nan_is_cut_and_kept_aside() {
    let sandbox = crate::sandbox();
    let a = set_up(&sandbox);
    let info = a.bead(["info"]).unwrap();
    let own = info["machine"].as_str().expect("the machine's id");
    let folder = a.store().join("events").join(own);
    let mut segments = entries(&folder, |name| name.ends_with(b".jsonl"));
    segments.sort();
    let segment = segments.pop().expect("a segment");
    let (before, fragment) = (std::fs::read(&segment).unwrap(), br#"{"v":1,"note":NaN}"#);
    std::fs::write(&segment, [before.as_slice(), fragment].concat()).unwrap();
    a.bead(["create", "after the fragment"]);
    assert!(std::fs::read(&segment).unwrap().starts_with(&before));
    let now = std::fs::read(&segment).unwrap();
    assert!(!now.windows(3).any(|bytes| bytes == b"NaN"), "{now:?}");
    let name = segment.file_name().expect("a name").as_encoded_bytes();
    let torn = [name, b".torn-"].concat();
    let aside = entries(&folder, |entry| entry.starts_with(&torn));
    let kept: Vec<Vec<u8>> = aside
        .iter()
        .map(|path| std::fs::read(path).unwrap())
        .collect();
    assert_eq!(kept, [fragment.to_vec()]);
    let integrity = a.bead(["info"]).unwrap()["integrity"].clone();
    assert_eq!(integrity, Json::Array(Vec::new()));
}

const PLANTED_ATTEMPT_ID: &str = "019a5555-5555-7000-8000-000000000002";

fn planted_blobs(sandbox: &Sandbox) -> (String, String) {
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
    let segment = json_line(&created) + "\n";
    let attempt = json_line(&claimed) + "\n";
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

fn publish_events_tree(sandbox: &Sandbox, tip: &str, events: &str) {
    let manifest = sandbox.origin_plumbing(&["rev-parse", &format!("{tip}:manifest.json")], None);
    let root_entries =
        format!("040000 tree {events}\tevents\n100644 blob {manifest}\tmanifest.json\n");
    let tree = sandbox.origin_plumbing(&["mktree"], Some(root_entries.as_bytes()));
    let commit = sandbox.origin_plumbing(
        &["commit-tree", &tree, "-p", tip, "-m", "planted remote tree"],
        None,
    );
    sandbox.origin_plumbing(&["update-ref", "refs/beads/journal", &commit, tip], None);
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

fn plant_raw_events_entry(sandbox: &Sandbox, mode: &str, name: &[u8], oid: &str) {
    let tip = sandbox.origin_plumbing(&["rev-parse", "refs/beads/journal"], None);
    let existing = sandbox.origin_plumbing(&["ls-tree", &format!("{tip}:events")], None);
    let mut raw = raw_tree_entry(mode, name, oid);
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
    let events = sandbox.origin_plumbing(
        &["hash-object", "-t", "tree", "--literally", "-w", "--stdin"],
        Some(&raw),
    );
    publish_events_tree(sandbox, &tip, &events);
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
fn path_traversal_entries_in_the_remote_tree_never_write_outside_events() {
    let sandbox = crate::sandbox();
    let existing = set_up(&sandbox);
    let (segment_blob, attempt_blob) = planted_blobs(&sandbox);
    let planted_folder = planted_machine_tree(&sandbox, &segment_blob, &attempt_blob);
    let expected_folders = folder_names(&existing.store().join("events"));
    let expected_titles = BTreeSet::from(["published".to_owned()]);

    let cases: [(&str, &str, &[u8], &str); 3] = [
        ("parent-dir", "40000", b"..", &planted_folder),
        ("dot-dir", "40000", b".", &planted_folder),
        ("slash-blob", "100644", b"../000001.jsonl", &segment_blob),
    ];
    for (label, mode, name, oid) in cases {
        plant_raw_events_entry(&sandbox, mode, name, oid);
        let fresh = Machine::new(&sandbox, &format!("fresh-{label}"));
        assert_clean_sync(
            &fresh,
            &expected_folders,
            &expected_titles,
            &format!("fresh {label}"),
        );

        plant_raw_events_entry(&sandbox, mode, name, oid);
        assert_clean_sync(
            &existing,
            &expected_folders,
            &expected_titles,
            &format!("existing {label}"),
        );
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
