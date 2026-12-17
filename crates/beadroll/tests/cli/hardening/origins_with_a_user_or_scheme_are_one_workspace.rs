use std::ffi::OsString;
use std::time::Duration;

use beadroll_test_support::{
    git, git_command, json_member, local_transport_env, run_within, shell_quoted,
};

use crate::fixtures::info_in as info;

#[test]
fn shapes_with_a_user_or_scheme_give_one_workspace_everywhere() {
    let ids = super::origin_workspaces([
        "git@host.example:org/repo.git",
        "ssh://git@host.example/org/repo.git",
        "https://host.example/org/repo.git",
        "git://host.example/org/repo.git",
    ]);
    assert_eq!(ids, [["987c37c1f56322a0"; 4]; 4]);
}

#[test]
fn scp_origin_with_a_user_syncs_over_ssh() {
    let sandbox = crate::sandbox();
    let url = "git@myhost:origin.git";
    let ssh = shell_quoted(sandbox.fake_ssh());
    let root = sandbox.root().to_str().expect("a UTF-8 path");
    let env = local_transport_env(
        sandbox.root(),
        &[("GIT_SSH_COMMAND", &ssh), ("FAKE_SSH_ROOT", root)],
    );
    let git_only: Vec<(OsString, OsString)> = env
        .iter()
        .filter(|(key, _)| key.as_encoded_bytes().starts_with(b"GIT_") || *key == "FAKE_SSH_ROOT")
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    let [mut a, mut b] = sandbox.machines(["a", "b"]);
    for machine in [&mut a, &mut b] {
        machine.set_origin(url);
        machine.extra.extend(git_only.iter().cloned());
    }
    let mut ls_remote = git_command();
    ls_remote
        .args(["ls-remote", "origin"])
        .current_dir(a.checkout())
        .env_clear()
        .envs(&env);
    let run = run_within(ls_remote, Duration::from_secs(60));
    assert!(
        run.status.success(),
        "git itself cannot reach {url}: {}",
        run.stderr
    );
    let worktree = sandbox.root().join("a-wt");
    let added = worktree.to_str().expect("a UTF-8 path");
    git(["worktree", "add", "-q", added], Some(a.checkout()));
    let made = a.run_json(["init", "--prefix", "ex", "--offline"]);
    made.assert_ok();
    let result = a.expect_json(["sync"]);
    assert_eq!(
        json_member(&result, "pushed").as_i64(),
        Some(1),
        "{result:?}"
    );
    assert_eq!(json_member(&result, "remote").as_str(), Some(url));
    let published = git(
        ["for-each-ref", "--format=%(refname)", "refs/beads"],
        Some(sandbox.origin()),
    );
    assert!(
        published
            .split_whitespace()
            .any(|name| name == "refs/beads/journal"),
        "the push did not reach the bare origin"
    );
    let seen = [
        ("clone", info(&a, None)),
        ("worktree", info(&a, Some(&worktree))),
        ("second clone", info(&b, None)),
    ];
    for (place, info) in &seen {
        assert_eq!(
            json_member(info, "workspace").as_str(),
            Some("606ef04ef5c6313e"),
            "{place}"
        );
        assert_eq!(json_member(info, "remote").as_str(), Some(url), "{place}");
    }
}
