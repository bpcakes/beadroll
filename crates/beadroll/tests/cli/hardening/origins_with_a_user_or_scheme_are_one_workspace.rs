use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::path::Path;
use std::process::{Command, ExitStatus};
use std::time::Duration;

use beadroll_test_support::{
    Json, Machine, ProcessGroup, Spawned, git, json_member, parse_json, shell_quoted,
};

type Env = BTreeMap<OsString, OsString>;

fn git_env(root: &Path, more: &[(&str, &str)]) -> Env {
    let home = root.join("v7-home");
    if !home.is_dir() {
        std::fs::create_dir(&home).unwrap();
    }
    let config = home.join("gitconfig");
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&config)
        .unwrap();
    let unwanted = [
        "http_proxy",
        "https_proxy",
        "all_proxy",
        "no_proxy",
        "ssh_askpass",
    ];
    let mut env: Env = std::env::vars_os()
        .filter(|(key, _)| {
            let lower = key.to_string_lossy().to_lowercase();
            !key.as_encoded_bytes().starts_with(b"GIT_") && !unwanted.contains(&lower.as_str())
        })
        .collect();
    env.insert("HOME".into(), home.clone().into());
    env.insert("XDG_CONFIG_HOME".into(), home.into());
    env.insert("GIT_CONFIG_GLOBAL".into(), config.into());
    for (key, value) in [
        ("GIT_CONFIG_NOSYSTEM", "1"),
        ("GIT_TERMINAL_PROMPT", "0"),
        ("NO_PROXY", "*"),
        ("no_proxy", "*"),
    ]
    .iter()
    .chain(more)
    {
        env.insert(key.into(), value.into());
    }
    env
}

fn info(machine: &Machine, cwd: Option<&Path>) -> Json {
    let mut invocation = machine.cmd(["info", "--json"]);
    if let Some(cwd) = cwd {
        invocation = invocation.cwd(cwd);
    }
    let proc = invocation.run();
    assert_eq!(proc.returncode(), 0, "{}", proc.stderr);
    parse_json(&proc.stdout).unwrap()
}

fn run_within(command: Command, timeout: Duration) -> (ExitStatus, String) {
    let run = Spawned::start(command, ProcessGroup::Inherited).communicate(timeout);
    (run.status, run.stderr)
}

#[test]
fn shapes_with_a_user_or_scheme_give_one_workspace_everywhere() {
    let sandbox = crate::sandbox();
    let one = Machine::new(&sandbox, "one");
    let two = Machine::new(&sandbox, "two");
    let worktree = sandbox.root().join("one-wt");
    let added = worktree.to_str().expect("a UTF-8 path");
    git(["worktree", "add", "-q", added], Some(one.checkout()));
    let sub = one.checkout().join("sub");
    std::fs::create_dir(&sub).unwrap();
    let mut ids = BTreeSet::new();
    let mut calls = 0;
    for url in [
        "git@host.example:org/repo.git",
        "ssh://git@host.example/org/repo.git",
        "https://host.example/org/repo.git",
        "git://host.example/org/repo.git",
    ] {
        for machine in [&one, &two] {
            git(
                ["remote", "set-url", "origin", url],
                Some(machine.checkout()),
            );
        }
        let places = [
            ("clone", &one, None),
            ("worktree", &one, Some(worktree.as_path())),
            ("subdirectory", &one, Some(sub.as_path())),
            ("second clone", &two, None),
        ];
        for (place, machine, cwd) in places {
            let data = info(machine, cwd);
            calls += 1;
            let workspace = json_member(&data, "workspace").as_str().expect("an id");
            ids.insert(workspace.to_owned());
            assert_eq!(
                json_member(&data, "remote").as_str(),
                Some(url),
                "{url} in the {place}"
            );
        }
    }
    assert_eq!(calls, 16);
    assert_eq!(ids, BTreeSet::from(["987c37c1f56322a0".to_owned()]));
}

#[test]
fn scp_origin_with_a_user_syncs_over_ssh() {
    let sandbox = crate::sandbox();
    let url = "git@myhost:origin.git";
    let ssh = shell_quoted(sandbox.fake_ssh());
    let root = sandbox.root().to_str().expect("a UTF-8 path");
    let env = git_env(
        sandbox.root(),
        &[("GIT_SSH_COMMAND", &ssh), ("FAKE_SSH_ROOT", root)],
    );
    let git_only: Vec<(OsString, OsString)> = env
        .iter()
        .filter(|(key, _)| key.as_encoded_bytes().starts_with(b"GIT_") || *key == "FAKE_SSH_ROOT")
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    let mut a = Machine::new(&sandbox, "a");
    let mut b = Machine::new(&sandbox, "b");
    for machine in [&mut a, &mut b] {
        git(
            ["remote", "set-url", "origin", url],
            Some(machine.checkout()),
        );
        machine.extra.extend(git_only.iter().cloned());
    }
    let mut ls_remote = Command::new("git");
    ls_remote
        .args(["ls-remote", "origin"])
        .current_dir(a.checkout())
        .env_clear()
        .envs(&env);
    let (status, stderr) = run_within(ls_remote, Duration::from_secs(60));
    assert!(status.success(), "git itself cannot reach {url}: {stderr}");
    let worktree = sandbox.root().join("a-wt");
    let added = worktree.to_str().expect("a UTF-8 path");
    git(["worktree", "add", "-q", added], Some(a.checkout()));
    let made = a.run(["init", "--prefix", "ex", "--offline", "--json"]);
    assert_eq!(made.returncode(), 0, "{}", made.stderr);
    let synced = a.run(["sync", "--json"]);
    assert_eq!(synced.returncode(), 0, "{}", synced.stderr);
    let result = parse_json(&synced.stdout).unwrap();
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
