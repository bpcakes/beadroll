use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use beadroll_test_support::{Json, Machine, Sandbox, code, json, json_line};

fn set_up(sandbox: &Sandbox) -> Machine {
    let a = Machine::new(sandbox, "u05-a");
    a.bead(["init", "--prefix", "ex"]);
    a.bead(["create", "published"]);
    a.bead(["sync"]);
    a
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
