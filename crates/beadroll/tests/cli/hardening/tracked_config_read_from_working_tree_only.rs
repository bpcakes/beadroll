use std::path::Path;

use beadroll_test_support::{Json, Machine, Sandbox, git, parse_json, path_text, printed_id};

fn workspace(info: Option<Json>) -> Json {
    let info = info.expect("bead info prints a record");
    let workspace = info.get("workspace").cloned();
    workspace.unwrap_or_else(|| panic!("no workspace in {info:?}"))
}

fn set_up(sandbox: &Sandbox) -> Machine {
    let a = Machine::new(sandbox, "a");
    git(["branch", "release-1"], Some(a.checkout()));
    git(["push", "-q", "origin", "release-1"], Some(a.checkout()));
    a
}

fn commit_and_push(checkout: &Path) {
    git(["add", ".beadroll.json"], Some(checkout));
    let identity = ["-c", "user.name=t", "-c", "user.email=t@example.invalid"];
    let commit = ["commit", "-q", "-m", "track bead"];
    git(identity.into_iter().chain(commit), Some(checkout));
    git(["push", "-q", "origin", "HEAD:main"], Some(checkout));
}

#[test]
fn worktree_on_an_older_branch_uses_the_repositorys_tracker() {
    let sandbox = crate::sandbox();
    let a = set_up(&sandbox);
    a.bead(["init", "--tracked"]);
    commit_and_push(a.checkout());
    let issue = printed_id(a.bead(["create", "fix the release build"]));
    a.bead(["sync"]);
    let tracked = workspace(a.bead(["info"]));
    let tree = sandbox.root().join("release-1");
    git(
        ["worktree", "add", "-q", path_text(&tree), "release-1"],
        Some(a.checkout()),
    );
    assert!(!tree.join(".beadroll.json").exists());
    assert_eq!(
        workspace(a.cmd(["info"]).cwd(&tree).json()),
        tracked,
        "a worktree of the same repository resolves to another workspace"
    );
    let show = a.cmd(["show", &issue, "--json"]).cwd(&tree).run();
    assert_eq!(show.returncode(), 0, "{}", show.stderr);
    let claim = a.cmd(["claim", &issue, "--json"]).cwd(&tree).run();
    assert_eq!(claim.returncode(), 0, "{}", claim.stderr);
    let bare = sandbox.root().join("bare.git");
    git(
        [
            "clone",
            "-q",
            "--bare",
            path_text(sandbox.origin()),
            path_text(&bare),
        ],
        None,
    );
    assert_eq!(
        workspace(a.cmd(["info"]).cwd(&bare).json()),
        tracked,
        "a bare clone resolves elsewhere"
    );
}

#[test]
fn older_branch_checkout_keeps_the_tracked_coordination_remote() {
    let sandbox = crate::sandbox();
    let a = set_up(&sandbox);
    let coordination = sandbox.bare("coordination.git");
    a.bead([
        "init",
        "--prefix",
        "tr",
        "--tracked",
        "--remote",
        path_text(&coordination),
    ]);
    commit_and_push(a.checkout());
    let issue = printed_id(a.bead(["create", "shared issue"]));
    a.bead(["sync"]);
    let c = Machine::new(&sandbox, "c");
    git(["checkout", "-q", "release-1"], Some(c.checkout()));
    let sync = c.run(["sync", "--json"]);
    assert_eq!(sync.returncode(), 0, "{}", sync.stderr);
    let resolved = coordination
        .canonicalize()
        .expect("the coordination remote");
    let result = parse_json(&sync.stdout).expect("sync --json prints JSON");
    assert_eq!(result["remote"].as_str(), Some(path_text(&resolved)));
    assert_eq!(c.show(&issue)["title"].as_str(), Some("shared issue"));
    let refs = git(
        [
            "--git-dir",
            path_text(sandbox.origin()),
            "for-each-ref",
            "--format=%(refname)",
            "refs/beads",
        ],
        None,
    );
    assert_eq!(refs, "", "bead published to the code origin");
}

#[test]
fn a_checkout_whose_name_ends_in_a_space_reads_its_tracked_config() {
    let sandbox = crate::sandbox();
    let m = Machine::new(&sandbox, "spaced");
    let dir = sandbox.root().join("repo ");
    std::fs::create_dir(&dir).unwrap();
    git(["init", "-q"], Some(&dir));
    std::fs::write(dir.join(".beadroll.json"), r#"{"workspace": "spaced"}"#).unwrap();
    let made = m
        .cmd(["init", "--prefix", "ex", "--offline", "--json"])
        .cwd(&dir)
        .run();
    assert_eq!(made.returncode(), 0, "{}", made.stderr);
    let shown = m.cmd(["info", "--json"]).cwd(&dir).run();
    assert_eq!(shown.returncode(), 0, "{}", shown.stderr);
    let info = parse_json(&shown.stdout).unwrap();
    assert_eq!(
        info["workspace_source"].as_str(),
        Some("tracked .beadroll.json"),
        "{info:?}"
    );
    assert_eq!(info["workspace"].as_str(), Some("spaced"));
    assert_eq!(info["name"].as_str(), Some("repo "));
}
