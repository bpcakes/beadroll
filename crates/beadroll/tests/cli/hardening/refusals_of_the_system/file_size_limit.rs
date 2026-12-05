use std::collections::BTreeSet;

use beadroll_test_support::{Json, Machine, failure_code, json_member};

use super::{limited, with_sh};

#[test]
fn file_size_limit_is_io_and_the_next_write_and_sync_are_clean() {
    if !with_sh() {
        return;
    }
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    a.bead(["sync"]);
    let other = Machine::new(&sandbox, "other");
    other.bead(["sync"]);
    let body = sandbox.root().join("big.txt");
    std::fs::write(&body, "z".repeat(300_000)).unwrap();
    let body = body.to_str().expect("a UTF-8 path");

    let created = limited(&a, "-f 200", &["create", "big", "--description-file", body]);
    assert!(!created.crashed(), "{}", created.stderr);
    assert_eq!(
        failure_code(&created).as_deref(),
        Some("IO"),
        "{}",
        created.stderr
    );
    assert!(
        created.stderr.contains("File too large: ") && created.stderr.contains(".jsonl"),
        "{}",
        created.stderr
    );
    let after = a.run(["create", "after", "--json"]);
    assert_eq!(after.returncode(), 0, "{}", after.stderr);
    other.bead(["create", "growth", "--description-file", body]);
    other.bead(["sync"]);
    let synced = limited(&a, "-f 200", &["sync"]);
    assert!(!synced.crashed(), "{}", synced.stderr);
    let code = failure_code(&synced);
    assert!(
        matches!(code.as_deref(), Some("IO" | "GIT_ERROR")),
        "{code:?}: {}",
        synced.stderr
    );
    assert!(
        synced.stderr.contains("File too large") || synced.stderr.contains("SIGXFSZ"),
        "{}",
        synced.stderr
    );
    let resynced = a.run(["sync", "--json"]);
    assert_eq!(resynced.returncode(), 0, "{}", resynced.stderr);
    let info = a.bead(["info"]).expect("bead info prints a record");
    assert_eq!(json_member(&info, "integrity"), &Json::Array(Vec::new()));
    let listed = a.bead(["list"]).expect("bead list prints a record");
    let issues = json_member(&listed, "issues").as_array().expect("a list");
    let titles: BTreeSet<&str> = issues
        .iter()
        .map(|issue| json_member(issue, "title").as_str().expect("a title"))
        .collect();
    assert!(titles.contains("growth"), "{titles:?}");
}
