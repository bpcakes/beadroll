use std::fs::Permissions;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

use beadroll_test_support::{Json, Machine, Run, parse_json, printed_id, skipped_as_root};

fn failed_call(run: &Run) -> (Option<String>, String) {
    if run.returncode() == 0 {
        return (None, run.stdout.clone());
    }
    if let Ok(document) = parse_json(&run.stderr) {
        let error = &document["error"];
        if let (Some(code), Some(message)) = (error["code"].as_str(), error["message"].as_str()) {
            return (Some(code.to_owned()), message.to_owned());
        }
    }
    let label = if run.crashed() {
        "CRASH"
    } else {
        "UNSTRUCTURED"
    };
    (Some(label.to_owned()), run.stderr.clone())
}

fn own_journal(machine: &Machine) -> PathBuf {
    let replica = std::fs::read_to_string(machine.home().join("replica.json")).unwrap();
    let replica = parse_json(&replica).unwrap();
    let id = replica.get("id").and_then(Json::as_str).expect("an id");
    machine.store().join("events").join(id)
}

struct Unreadable {
    path: PathBuf,
    old: u32,
}

impl Unreadable {
    fn new(path: &Path, mode: u32) -> Unreadable {
        let old = std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        std::fs::set_permissions(path, Permissions::from_mode(mode)).unwrap();
        Unreadable {
            path: path.to_owned(),
            old,
        }
    }
}

impl Drop for Unreadable {
    fn drop(&mut self) {
        let _ = std::fs::set_permissions(&self.path, Permissions::from_mode(self.old));
    }
}

#[test]
fn unlistable_own_journal_is_io_not_no_tracker() {
    if skipped_as_root("root ignores directory modes") {
        return;
    }
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "store-a");
    a.bead(["init", "--prefix", "ex"]);
    let key = printed_id(a.bead(["create", "x"]));
    let journal = own_journal(&a);
    let _mode = Unreadable::new(&journal, 0o000);
    let (code, message) = failed_call(&a.run(["show", &key, "--json"]));
    assert_eq!(code.as_deref(), Some("IO"), "{message}");
    let journal = journal.to_str().unwrap();
    assert!(message.contains(journal), "{journal} not in {message}");
}

#[test]
fn unlistable_claims_do_not_turn_a_claimed_issue_ready() {
    if skipped_as_root("root ignores directory modes") {
        return;
    }
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "store-a");
    a.bead(["init", "--prefix", "ex"]);
    let key = printed_id(a.bead(["create", "x"]));
    a.bead(["update", &key, "--claim"]);
    assert_eq!(a.show(&key)["status"].as_str(), Some("in_progress"));
    let _mode = Unreadable::new(&own_journal(&a).join("claims"), 0o000);
    let (code, message) = failed_call(&a.run(["ready", "--json"]));
    assert_eq!(
        code.as_deref(),
        Some("IO"),
        "ready answered from a journal it could not read: {message}"
    );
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
    let _mode = Unreadable::new(&own_journal(&b), 0o300);
    let (code, message) = failed_call(&b.run(["create", "second", "--json"]));
    if code.is_none() {
        let key = parse_json(&message).unwrap()["id"]
            .as_str()
            .expect("an id")
            .to_owned();
        std::fs::set_permissions(own_journal(&b), Permissions::from_mode(0o700)).unwrap();
        let shown = b.run(["show", &key, "--json"]);
        assert_eq!(
            shown.returncode(),
            0,
            "create returned {key} but it is gone: {}",
            shown.stderr.trim()
        );
    }
    assert_eq!(code.as_deref(), Some("IO"), "{message}");
}

#[test]
fn store_that_is_not_a_directory_is_io() {
    if skipped_as_root("root ignores directory modes") {
        return;
    }
    let sandbox = crate::sandbox();
    let mut a = Machine::new(&sandbox, "store-a");
    a.bead(["init", "--prefix", "ex"]);
    let key = printed_id(a.bead(["create", "x"]));
    let not_a_dir = sandbox.root().join("home-file");
    std::fs::write(&not_a_dir, "not a directory\n").unwrap();
    a.extra
        .insert("BEAD_HOME".into(), not_a_dir.into_os_string());
    for args in [vec!["show", key.as_str()], vec!["info"]] {
        let (code, message) = failed_call(&a.run(args.iter().chain(&["--json"])));
        assert_eq!(code.as_deref(), Some("IO"), "{}: {message}", args[0]);
    }
}

#[test]
fn unenterable_store_is_io_not_no_tracker() {
    if skipped_as_root("root ignores directory modes") {
        return;
    }
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "store-a");
    a.bead(["init", "--prefix", "ex"]);
    let key = printed_id(a.bead(["create", "x"]));
    let _mode = Unreadable::new(&a.store(), 0o000);
    for args in [vec!["show", key.as_str()], vec!["info"]] {
        let (code, message) = failed_call(&a.run(args.iter().chain(&["--json"])));
        assert_eq!(code.as_deref(), Some("IO"), "{}: {message}", args[0]);
    }
}
