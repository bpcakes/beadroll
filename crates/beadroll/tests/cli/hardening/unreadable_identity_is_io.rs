use std::fs::Permissions;
use std::os::unix::fs::PermissionsExt as _;
use std::path::PathBuf;

use beadroll_test_support::{Machine, Run, Sandbox, parse_json, skipped_as_root};

fn failed_call(run: &Run) -> (Option<String>, String) {
    if run.crashed() {
        return (Some("TRACEBACK".to_owned()), run.stderr.clone());
    }
    if let Ok(document) = parse_json(&run.stderr) {
        let error = &document["error"];
        if let (Some(code), Some(message)) = (error["code"].as_str(), error["message"].as_str()) {
            return (Some(code.to_owned()), message.to_owned());
        }
    }
    (None, run.stderr.clone())
}

struct Setup {
    a: Machine,
    key: String,
    replica: PathBuf,
}

fn set_up(sandbox: &Sandbox) -> Setup {
    let a = Machine::new(sandbox, "a");
    a.bead(["init", "--prefix", "gi"]);
    let created = a.bead(["create", "x"]).expect("bead printed a result");
    let key = created["id"].as_str().expect("an id").to_owned();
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
    std::fs::set_permissions(&replica, Permissions::from_mode(0o000)).unwrap();
    let closed = a.run(["close", &key, "--json"]);
    std::fs::set_permissions(&replica, Permissions::from_mode(0o600)).unwrap();
    assert_eq!(closed.returncode(), 1, "{}", closed.stderr);
    let (code, message) = failed_call(&closed);
    assert_eq!(
        (code.as_deref(), message.contains("mint a new")),
        (Some("IO"), false),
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
    assert_eq!(
        failed_call(&closed).0.as_deref(),
        Some("IDENTITY"),
        "{}",
        closed.stderr
    );
}
