use crate::hardening::reclone;
use beadroll_test_support::{Machine, git, path_text};

fn track(machine: &Machine) {
    machine.bead(["init", "--prefix", "fz", "--tracked"]);
    crate::fixtures::commit_tracked_file(machine, "track bead");
}

#[test]
fn set_url_is_followed() {
    let (sandbox, a) = crate::fresh_machine("a");
    track(&a);
    let issue = a.create("one");
    a.sync();
    let moved = sandbox.root().join("moved.git");
    std::fs::rename(sandbox.origin(), &moved).expect("the repository moves");
    a.set_origin(&moved);
    git(["fetch", "-q", "origin"], Some(a.checkout()));
    let sync = a.run_json(["sync"]);
    sync.assert_ok();
    let info = a.info();
    assert_eq!(info["remote"].as_str(), Some(path_text(&moved)));
    let claim = a.run_json(["claim", &issue]);
    claim.assert_ok();
}

#[test]
fn moved_repository_does_not_split_the_crew() {
    let (sandbox, a) = crate::fresh_machine("a");
    track(&a);
    let issue = a.create("contested");
    a.sync();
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
    a.set_origin(&new_home);
    let b = Machine::new(&sandbox, "b");
    reclone(&b, &new_home);
    b.sync();
    b.bead(["claim", &issue]);
    let claim = a.run_json(["claim", &issue]);
    let printed: String = claim.stdout.chars().take(120).collect();
    assert_ne!(
        claim.returncode(),
        0,
        "two exclusive claims of one issue were both confirmed: {printed}"
    );
    claim.assert_error_code("ALREADY_CLAIMED");
}
