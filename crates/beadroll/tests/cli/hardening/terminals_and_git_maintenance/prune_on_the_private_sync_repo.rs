use beadroll_test_support::{Machine, alongside, code, git_command};
use std::process::Stdio;

use super::converge_and_compare;

#[test]
fn prune_now_on_the_private_sync_repo_during_syncs_is_transient() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    let b = Machine::new(&sandbox, "b");
    a.bead(["init", "--prefix", "ex"]);
    a.bead(["sync"]);
    b.bead(["sync"]);
    let sync_git = a.store().join("sync.git");
    assert!(sync_git.is_dir(), "{}", sync_git.display());
    let mut codes = Vec::new();
    alongside(
        || {
            for i in 0..30 {
                a.bead(["create", &format!("t{i}")]);
                let run = a.run(["sync", "--json"]);
                if run.returncode() != 0 {
                    codes.push(code(&run));
                }
            }
        },
        |done| {
            while !done() {
                let _ = git_command()
                    .arg("--git-dir")
                    .arg(&sync_git)
                    .args(["gc", "--prune=now", "--quiet"])
                    .stdin(Stdio::null())
                    .output();
            }
        },
    );
    let transient = ["GIT_ERROR", "REMOTE_UNREACHABLE", "SYNC_REPO_DAMAGED"];
    assert!(
        codes.iter().all(|code| transient.contains(&code.as_str())),
        "{codes:?}"
    );
    converge_and_compare(&[&a, &b], sandbox.origin());
    let listed = b.bead(["list", "--all", "--limit", "0"]).expect("a list");
    let issues = listed["issues"].as_array().expect("a list of issues");
    assert_eq!(issues.len(), 30);
}
