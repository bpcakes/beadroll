use beadroll_test_support::{Machine, RestoreMode, Sandbox, json_id, parse_json, skipped_as_root};
use std::path::PathBuf;

use crate::fixtures::error_message;

fn own_journal(machine: &Machine) -> PathBuf {
    machine.store().join("events").join(machine.replica_id())
}

fn tracker(sandbox: &Sandbox) -> (Machine, String) {
    let a = Machine::new(sandbox, "store-a").initialized("ex");
    let key = a.create("x");
    (a, key)
}

fn assert_unreadable(machine: &Machine, key: &str) {
    for args in [&["show", key, "--json"][..], &["info", "--json"]] {
        error_message(&machine.run(args), "IO");
    }
}

#[test]
fn unlistable_own_journal_is_io_not_no_tracker() {
    if skipped_as_root("root ignores directory modes") {
        return;
    }
    let sandbox = crate::sandbox();
    let (a, key) = tracker(&sandbox);
    let journal = own_journal(&a);
    let _mode = RestoreMode::set(&journal, 0o000);
    let message = error_message(&a.run(["show", &key, "--json"]), "IO");
    let journal = journal.to_str().unwrap();
    assert!(message.contains(journal), "{journal} not in {message}");
}

#[test]
fn unlistable_claims_do_not_turn_a_claimed_issue_ready() {
    if skipped_as_root("root ignores directory modes") {
        return;
    }
    let sandbox = crate::sandbox();
    let (a, key) = tracker(&sandbox);
    a.bead(["update", &key, "--claim"]);
    assert_eq!(a.show(&key)["status"].as_str(), Some("in_progress"));
    let _mode = RestoreMode::set(&own_journal(&a).join("claims"), 0o000);
    error_message(&a.run(["ready", "--json"]), "IO");
}

#[test]
fn create_into_an_unlistable_journal_is_refused_not_lost() {
    if skipped_as_root("root ignores directory modes") {
        return;
    }
    let sandbox = crate::sandbox();
    let (a, b) = (
        Machine::new(&sandbox, "store-a"),
        Machine::new(&sandbox, "store-b"),
    );
    a.bead(["init", "--prefix", "ex"]);
    a.bead(["sync"]);
    b.bead(["sync"]);
    b.bead(["create", "first"]);
    let mode = RestoreMode::set(&own_journal(&b), 0o300);
    let result = b.run(["create", "second", "--json"]);
    if result.returncode() == 0 {
        let key = json_id(&parse_json(&result.stdout).unwrap());
        drop(mode);
        let shown = b.run(["show", &key, "--json"]);
        assert_eq!(
            shown.returncode(),
            0,
            "create returned {key} but it is gone: {}",
            shown.stderr.trim()
        );
    }
    error_message(&result, "IO");
}

#[test]
fn store_that_is_not_a_directory_is_io() {
    if skipped_as_root("root ignores directory modes") {
        return;
    }
    let sandbox = crate::sandbox();
    let (mut a, key) = tracker(&sandbox);
    let not_a_dir = sandbox.root().join("home-file");
    std::fs::write(&not_a_dir, "not a directory\n").unwrap();
    a.extra
        .insert("BEAD_HOME".into(), not_a_dir.into_os_string());
    assert_unreadable(&a, &key);
}

#[test]
fn unenterable_store_is_io_not_no_tracker() {
    if skipped_as_root("root ignores directory modes") {
        return;
    }
    let sandbox = crate::sandbox();
    let (a, key) = tracker(&sandbox);
    let _mode = RestoreMode::set(&a.store(), 0o000);
    assert_unreadable(&a, &key);
}
