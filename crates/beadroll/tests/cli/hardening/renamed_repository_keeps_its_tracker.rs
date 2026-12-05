use std::path::PathBuf;

use crate::hardening::reclone;
use beadroll_test_support::{Machine, Sandbox, code, git, parse_json, path_text, printed_id};

fn set_up(sandbox: &Sandbox) -> (Machine, String) {
    let a = Machine::new(sandbox, "a");
    a.bead(["init", "--prefix", "rn"]);
    let issue = printed_id(a.bead(["create", "one"]));
    a.bead(["sync"]);
    (a, issue)
}

fn move_repository(sandbox: &Sandbox) -> PathBuf {
    let renamed = sandbox.root().join("renamed.git");
    std::fs::rename(sandbox.origin(), &renamed).expect("the repository moves");
    renamed
}

#[test]
fn machine_that_updates_origin_keeps_its_tracker() {
    let sandbox = crate::sandbox();
    let (a, issue) = set_up(&sandbox);
    let renamed = move_repository(&sandbox);
    git(
        ["remote", "set-url", "origin", path_text(&renamed)],
        Some(a.checkout()),
    );
    let sync = a.run(["sync", "--json"]);
    assert_eq!(sync.returncode(), 0, "{}", sync.stderr);
    assert_eq!(a.show(&issue)["title"].as_str(), Some("one"));
    a.bead(["claim", &issue]);
}

#[test]
fn fresh_clone_under_the_new_url_uses_the_published_tracker() {
    let sandbox = crate::sandbox();
    let (_, issue) = set_up(&sandbox);
    let (c, d) = (Machine::new(&sandbox, "c"), Machine::new(&sandbox, "d"));
    let renamed = move_repository(&sandbox);
    reclone(&c, &renamed);
    let sync = c.run(["sync", "--json"]);
    assert_eq!(sync.returncode(), 0, "{}", sync.stderr);
    assert_eq!(c.show(&issue)["title"].as_str(), Some("one"));
    let listed = c.bead(["list"]).expect("bead list prints a record");
    assert_eq!(listed["total"].as_i64(), Some(1));
    let unrelated = sandbox.clone("unrelated", Some(&sandbox.bare("unrelated.git")));
    reclone(&d, &renamed);
    let foreign = d
        .cmd(["sync", "--remote", path_text(&renamed), "--json"])
        .cwd(&unrelated)
        .run();
    assert_eq!(code(&foreign), "WORKSPACE_MISMATCH", "{}", foreign.stdout);
    let error = parse_json(&foreign.stderr).expect("a structured error");
    let message = error["error"]["message"].as_str().expect("its message");
    assert!(message.contains("BEAD_WORKSPACE="), "{message}");
    let listed = d.cmd(["list", "--json"]).cwd(&unrelated).run();
    assert_eq!(code(&listed), "NOT_INITIALIZED");
}
