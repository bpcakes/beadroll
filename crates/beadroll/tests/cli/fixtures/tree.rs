use std::collections::BTreeSet;
use std::os::unix::ffi::OsStringExt as _;
use std::path::Path;

use beadroll_test_support::Sandbox;

pub(crate) fn publish_root_tree_on(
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

pub(crate) fn publish_events_tree_on(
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

pub(crate) fn plant_named_machine_folder(sandbox: &Sandbox, name: &[u8], folder: &str) -> String {
    let tip = sandbox.journal_tip();
    let mut listing = sandbox.origin_bytes(&["ls-tree", "-z", &format!("{tip}:events")]);
    listing.extend_from_slice(format!("040000 tree {folder}\t").as_bytes());
    listing.extend_from_slice(name);
    listing.push(0);
    let events = sandbox.origin_plumbing(&["mktree", "-z"], Some(&listing));
    publish_events_tree_on(sandbox, "refs/beads/journal", &tip, &events)
}

pub(crate) fn folder_names(dir: &Path) -> BTreeSet<Vec<u8>> {
    if !dir.exists() {
        return BTreeSet::new();
    }
    std::fs::read_dir(dir)
        .expect("the events folder")
        .map(|entry| entry.expect("a directory entry").file_name().into_vec())
        .collect()
}
