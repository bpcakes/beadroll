use std::path::{Path, PathBuf};

use super::{git_with_env, scratch_git_config};
use beadroll_test_support::{Json, Machine, Sandbox};

fn set_up(sandbox: &Sandbox) -> Machine {
    let mut a = Machine::new(sandbox, "a");
    a.extra.extend(scratch_git_config(sandbox, ""));
    a.initialized("mg")
}

fn git(a: &Machine, args: &[&str], cwd: &Path) -> String {
    git_with_env(args, Some(cwd), &a.extra)
}

fn close_on_a_feature_branch(sandbox: &Sandbox, a: &Machine) -> (String, PathBuf) {
    let key = a.create("one");
    let tree = sandbox.root().join("wt");
    let worktree = tree.to_str().unwrap();
    let add = ["worktree", "add", "-q", worktree, "-b", "feat"];
    git(a, &add, a.checkout());
    std::fs::write(tree.join("f"), "x").unwrap();
    git(a, &["add", "f"], &tree);
    git(a, &["commit", "-q", "-m", "feat"], &tree);
    a.cmd(["close", &key, "-r", "done"]).cwd(&tree).json();
    (key, tree)
}

fn merged(a: &Machine, key: &str) -> Json {
    a.show(key).get("merged").expect("show's merged").clone()
}

#[test]
fn commit_on_origin_main_is_merged_although_local_main_is_stale() {
    let sandbox = crate::sandbox();
    let a = set_up(&sandbox);
    let (key, tree) = close_on_a_feature_branch(&sandbox, &a);
    assert_eq!(merged(&a, &key), Json::Bool(false));
    git(&a, &["push", "-q", "origin", "feat:main"], &tree);
    git(&a, &["fetch", "-q", "origin"], a.checkout());
    let shown = a.show(&key);
    let closed_on = shown.get("closed_on").expect("show's closed_on");
    let closing = closed_on.get("commit").expect("the closing commit");
    let closing = closing.as_str().expect("a commit");
    let ancestor = [
        "merge-base",
        "--is-ancestor",
        closing,
        "refs/remotes/origin/main",
    ];
    git(&a, &ancestor, a.checkout());
    assert_ne!(
        git(&a, &["rev-parse", "refs/heads/main"], a.checkout()),
        git(&a, &["rev-parse", "refs/remotes/origin/main"], a.checkout())
    );
    let human = a.run(["show", &key]);
    assert_eq!(human.returncode(), 0, "{}", human.stderr);
    assert_eq!(
        merged(&a, &key),
        Json::Bool(true),
        "a closing commit already on origin/main is reported as not merged: {}",
        human.stdout
    );
    assert!(
        human.stdout.contains("merged into the default branch"),
        "{}",
        human.stdout
    );
}

#[test]
fn default_branch_with_a_slash_is_looked_up_whole() {
    let sandbox = crate::sandbox();
    let a = set_up(&sandbox);
    let (key, tree) = close_on_a_feature_branch(&sandbox, &a);
    let push = ["push", "-q", "origin", "feat:refs/heads/release/main"];
    git(&a, &push, &tree);
    git(&a, &["fetch", "-q", "origin"], a.checkout());
    let head = [
        "symbolic-ref",
        "refs/remotes/origin/HEAD",
        "refs/remotes/origin/release/main",
    ];
    git(&a, &head, a.checkout());
    assert_eq!(
        merged(&a, &key),
        Json::Bool(true),
        "a closing commit on origin/release/main (the default branch) is reported as not merged"
    );
}
