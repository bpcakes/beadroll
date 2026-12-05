use std::path::{Path, PathBuf};
use std::process::Stdio;

use beadroll_test_support::{Machine, Sandbox, git, path_text, printed_id};

fn has_journal(repo: &Path) -> bool {
    let status = beadroll_test_support::git_command()
        .arg("--git-dir")
        .arg(repo)
        .args(["rev-parse", "-q", "--verify", "refs/beads/journal"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .expect("git starts");
    status.success()
}

fn mirror_machine(sandbox: &Sandbox, name: &str) -> (Machine, PathBuf) {
    let mirror = sandbox.root().join("mirror.git");
    let origin = path_text(sandbox.origin());
    if !mirror.exists() {
        git(
            ["clone", "-q", "--mirror", origin, path_text(&mirror)],
            None,
        );
    }
    let m = Machine::new(sandbox, name);
    git(
        ["remote", "set-url", "origin", path_text(&mirror)],
        Some(m.checkout()),
    );
    git(
        ["remote", "set-url", "--push", "origin", origin],
        Some(m.checkout()),
    );
    let pushes_to = git(
        ["remote", "get-url", "--push", "origin"],
        Some(m.checkout()),
    );
    assert_eq!(pushes_to.trim(), origin);
    (m, mirror)
}

#[test]
fn pushurl_receives_the_tracker() {
    let sandbox = crate::sandbox();
    let (m, mirror) = mirror_machine(&sandbox, "m");
    m.bead(["init", "--prefix", "pu"]);
    m.bead(["create", "one"]);
    let sync = m.run(["sync", "--json"]);
    assert_eq!(sync.returncode(), 0, "{}", sync.stderr);
    assert!(
        has_journal(sandbox.origin()),
        "the tracker was not published where `git push origin` goes (the pushurl)"
    );
    assert!(
        !has_journal(&mirror),
        "the tracker was published to the fetch-only mirror"
    );
}

#[test]
fn mirror_fetching_machine_joins_the_crews_tracker() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    a.bead(["init", "--prefix", "pu"]);
    let issue = printed_id(a.bead(["create", "one"]));
    a.bead(["sync"]);
    let (m, _) = mirror_machine(&sandbox, "m");
    let sync = m.run(["sync", "--json"]);
    assert_eq!(sync.returncode(), 0, "{}", sync.stderr);
    assert_eq!(m.show(&issue)["title"].as_str(), Some("one"));
    let added = printed_id(m.bead(["create", "two"]));
    m.bead(["sync"]);
    a.bead(["sync"]);
    assert_eq!(a.show(&added)["title"].as_str(), Some("two"));
}

#[test]
fn second_url_does_not_move_the_tracker() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    a.bead(["init", "--prefix", "pu"]);
    let issue = printed_id(a.bead(["create", "one"]));
    a.bead(["sync"]);
    let origin = path_text(sandbox.origin());
    let backup = sandbox.root().join("backup.git");
    git(["clone", "-q", "--bare", origin, path_text(&backup)], None);
    let c = Machine::new(&sandbox, "c");
    git(
        ["remote", "set-url", "--add", "origin", path_text(&backup)],
        Some(c.checkout()),
    );
    let fetches_from = git(["remote", "get-url", "origin"], Some(c.checkout()));
    assert_eq!(fetches_from.trim(), origin);
    let info = c.bead(["info"]).expect("bead info prints a record");
    assert_eq!(info["remote"].as_str(), Some(origin));
    let sync = c.run(["sync", "--json"]);
    assert_eq!(sync.returncode(), 0, "{}", sync.stderr);
    assert_eq!(c.show(&issue)["title"].as_str(), Some("one"));
    assert!(!has_journal(&backup));
}
