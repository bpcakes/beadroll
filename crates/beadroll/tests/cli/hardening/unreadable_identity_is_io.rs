use beadroll_test_support::{Machine, RestoreMode, Sandbox, skipped_as_root};
use std::path::PathBuf;

use crate::fixtures::error_message;

struct Setup {
    a: Machine,
    key: String,
    replica: PathBuf,
}

fn set_up(sandbox: &Sandbox) -> Setup {
    let a = Machine::new(sandbox, "a").initialized("gi");
    let key = a.create("x");
    a.bead(["claim", &key]);
    let replica = a.home().join("replica.json");
    Setup { a, key, replica }
}

#[test]
fn unreadable_identity_is_io_and_does_not_advise_a_new_identity() {
    if skipped_as_root("root reads a mode-000 file") {
        return;
    }
    let sandbox = crate::sandbox();
    let Setup { a, key, replica } = set_up(&sandbox);
    let mode = RestoreMode::set(&replica, 0o000);
    let closed = a.run(["close", &key, "--json"]);
    drop(mode);
    let message = error_message(&closed, "IO");
    assert!(
        !message.contains("mint a new"),
        "a permission problem is reported as a damaged identity: {}",
        closed.stderr.trim()
    );
    let again = a.run(["close", &key, "--json"]);
    assert_eq!(again.returncode(), 0, "{}", again.stderr);
    assert_eq!(a.show(&key)["status"].as_str(), Some("closed"));
}

#[test]
fn guard_undecodable_identity_stays_a_structured_identity_error() {
    if skipped_as_root("root reads a mode-000 file") {
        return;
    }
    let sandbox = crate::sandbox();
    let Setup { a, key, replica } = set_up(&sandbox);
    std::fs::write(&replica, b"{\"id\": \"\xff\xfe\"}\n").unwrap();
    let closed = a.run(["close", &key, "--json"]);
    error_message(&closed, "IDENTITY");
}
