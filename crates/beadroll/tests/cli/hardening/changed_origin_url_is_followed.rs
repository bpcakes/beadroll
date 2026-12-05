use crate::hardening::reclone;
use beadroll_test_support::{Machine, code, git, path_text, printed_id};

fn track(machine: &Machine) {
    machine.bead(["init", "--prefix", "fz", "--tracked"]);
    let checkout = machine.checkout();
    git(["add", ".beadroll.json"], Some(checkout));
    let identity = ["-c", "user.name=t", "-c", "user.email=t@example.invalid"];
    let commit = ["commit", "-q", "-m", "track bead"];
    git(identity.into_iter().chain(commit), Some(checkout));
    git(["push", "-q", "origin", "HEAD:main"], Some(checkout));
}

#[test]
fn set_url_is_followed() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    track(&a);
    let issue = printed_id(a.bead(["create", "one"]));
    a.bead(["sync"]);
    let moved = sandbox.root().join("moved.git");
    std::fs::rename(sandbox.origin(), &moved).expect("the repository moves");
    git(
        ["remote", "set-url", "origin", path_text(&moved)],
        Some(a.checkout()),
    );
    git(["fetch", "-q", "origin"], Some(a.checkout()));
    let sync = a.run(["sync", "--json"]);
    assert_eq!(sync.returncode(), 0, "{}", sync.stderr);
    let info = a.bead(["info"]).expect("bead info prints a record");
    assert_eq!(info["remote"].as_str(), Some(path_text(&moved)));
    let claim = a.run(["claim", &issue, "--json"]);
    assert_eq!(claim.returncode(), 0, "{}", claim.stderr);
}

#[test]
fn moved_repository_does_not_split_the_crew() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    track(&a);
    let issue = printed_id(a.bead(["create", "contested"]));
    a.bead(["sync"]);
    let new_home = sandbox.root().join("new-home.git");
    git(
        [
            "clone",
            "-q",
            "--mirror",
            path_text(sandbox.origin()),
            path_text(&new_home),
        ],
        None,
    );
    git(
        ["remote", "set-url", "origin", path_text(&new_home)],
        Some(a.checkout()),
    );
    let b = Machine::new(&sandbox, "b");
    reclone(&b, &new_home);
    b.bead(["sync"]);
    b.bead(["claim", &issue]);
    let claim = a.run(["claim", &issue, "--json"]);
    let printed: String = claim.stdout.chars().take(120).collect();
    assert_ne!(
        claim.returncode(),
        0,
        "two exclusive claims of one issue were both confirmed: {printed}"
    );
    assert_eq!(code(&claim), "ALREADY_CLAIMED");
}
