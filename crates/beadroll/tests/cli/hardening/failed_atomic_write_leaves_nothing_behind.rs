use crate::fixtures::error_message;
use beadroll_test_support::{Machine, Run, Sandbox, descendants, ulimit_block};
use std::path::Path;

fn setup(sandbox: &Sandbox) -> (Machine, Vec<String>) {
    let m = Machine::new(sandbox, "atomic").initialized("ex");
    let keys = (0..6)
        .map(|n| {
            let title = format!("issue {n} {}", "x".repeat(100));
            m.create(&title)
        })
        .collect();
    (m, keys)
}

fn leftovers(root: &Path) -> Vec<String> {
    let mut paths = Vec::new();
    paths.extend(descendants(root));
    let mut found: Vec<String> = paths
        .iter()
        .filter(|path| {
            let name = path.file_name().unwrap().as_encoded_bytes();
            name.len() >= 5 && name.starts_with(b".") && name.ends_with(b".tmp")
        })
        .map(|path| path.strip_prefix(root).unwrap().display().to_string())
        .collect();
    found.sort();
    found
}

fn limited(machine: &Machine, dir: &Path, kib: u64, args: &[&str]) -> Run {
    let blocks = kib * 1024 / ulimit_block(dir);
    super::refusals_of_the_system::limited(machine, &format!("-f {blocks}"), args)
}

#[test]
fn export_onto_a_directory_leaves_no_copy_and_names_the_target() {
    let sandbox = crate::sandbox();
    let (m, _) = setup(&sandbox);
    std::fs::create_dir(m.checkout().join("out")).unwrap();
    let failed = m.run(["export", "-o", "out", "--json"]);
    let message = error_message(&failed, "IO");
    assert_eq!(
        leftovers(m.checkout()),
        Vec::<String>::new(),
        "a failed export left a temporary copy in the checkout"
    );
    assert!(
        !message.contains(".tmp"),
        "the error names a temporary file the user never gave: {message}"
    );
    assert!(message.contains("out"), "{message}");
}

#[test]
fn export_that_cannot_be_written_whole_leaves_nothing() {
    let sandbox = crate::sandbox();
    let (m, _) = setup(&sandbox);
    let failed = limited(&m, sandbox.root(), 1, &["export", "-o", "big.jsonl"]);
    error_message(&failed, "IO");
    assert!(!m.checkout().join("big.jsonl").exists());
    assert_eq!(
        leftovers(m.checkout()),
        Vec::<String>::new(),
        "the failed export left a copy"
    );
    let again = m.run(["export", "-o", "big.jsonl"]);
    assert_eq!(again.returncode(), 0, "{}", again.stderr);
    assert_eq!(
        leftovers(m.checkout()),
        Vec::<String>::new(),
        "a failed export left a partial copy in the checkout"
    );
}

#[test]
fn failed_store_write_leaves_no_temporary_file() {
    let sandbox = crate::sandbox();
    let (m, keys) = setup(&sandbox);
    let big = sandbox.root().join("description.txt");
    std::fs::write(&big, "d".repeat(100_000)).unwrap();
    let big = big.to_str().expect("a UTF-8 path");
    let args = ["update", &keys[0], "--claim", "--description-file", big];
    let failed = limited(&m, sandbox.root(), 16, &args);
    error_message(&failed, "IO");
    assert_eq!(
        leftovers(&m.store()),
        Vec::<String>::new(),
        "the failed write left its file"
    );
    let synced = m.run(["sync", "--json"]);
    assert_eq!(synced.returncode(), 0, "{}", synced.stderr);
    assert_eq!(
        leftovers(&m.store()),
        Vec::<String>::new(),
        "a failed store write left its temporary file"
    );
}
