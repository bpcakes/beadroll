mod fixture;
mod legacy_dependencies;
mod legacy_folders;
mod local_symlinks;
mod tree_entries;
mod tree_repairs;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use beadroll_test_support::{Json, Machine, Sandbox, code};
use fixture::{
    issue_titles, plant_named_machine_folder, planted_lines_for, publish_root_tree_on, set_up,
};

fn publish_manifest(sandbox: &Sandbox, manifest: &[u8]) -> String {
    let tip = sandbox.journal_tip();
    let events = sandbox.origin_plumbing(&["rev-parse", &format!("{tip}:events")], None);
    let blob = sandbox.origin_blob(manifest);
    let entries = format!("040000 tree {events}\tevents\n100644 blob {blob}\tmanifest.json\n");
    let tree = sandbox.origin_tree(&entries);
    publish_root_tree_on(sandbox, "refs/beads/journal", &tip, &tree)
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
        let now = sandbox.journal_tip();
        assert_eq!(now, tip, "format={spelling}");
    }
}

#[test]
fn only_segments_numbered_in_ascii_digits_are_merged() {
    let sandbox = crate::sandbox();
    set_up(&sandbox);
    let (line, _) = planted_lines_for("ffffffff", "ex-planted", "planted");
    let blob = sandbox.origin_blob(line.as_bytes());
    let name = "٠".repeat(5) + "١.jsonl";
    let entry = format!("100644 blob {blob}\t{name}\n");
    let folder = sandbox.origin_tree(&entry);
    plant_named_machine_folder(&sandbox, b"ffffffff", &folder);
    let b = Machine::new(&sandbox, "u06-b").synced();
    assert_eq!(issue_titles(&b), BTreeSet::from(["published".to_owned()]));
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
