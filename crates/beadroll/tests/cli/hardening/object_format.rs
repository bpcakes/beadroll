use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::Path;
use std::process::{Command, Stdio};

use crate::hardening::scratch_git_config;
use beadroll_test_support::{Machine, Sandbox, path_text, printed_id};

type Env = BTreeMap<OsString, OsString>;

fn git(args: &[&str], cwd: Option<&Path>, env: &Env) -> String {
    let inherited = std::env::vars_os();
    let kept = inherited.filter(|(key, _)| !key.as_encoded_bytes().starts_with(b"GIT_"));
    let mut command = Command::new("git");
    command
        .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
        .args(args)
        .env_clear()
        .envs(kept)
        .envs(env)
        .stdin(Stdio::null());
    if let Some(dir) = cwd {
        command.current_dir(dir);
    }
    let output = command.output().expect("git starts");
    assert!(
        output.status.success(),
        "git {}: {}",
        args.join(" "),
        String::from_utf8_lossy(&output.stderr)
    );
    let printed = String::from_utf8(output.stdout).expect("git's output is UTF-8");
    printed.trim().to_owned()
}

fn machines(sandbox: &Sandbox, genv: &Env) -> (Machine, Machine) {
    let (mut a, mut b) = (Machine::new(sandbox, "a"), Machine::new(sandbox, "b"));
    a.extra.extend(genv.clone());
    b.extra.extend(genv.clone());
    (a, b)
}

fn sync_git_format(machine: &Machine, plain: &Env) -> String {
    let sync_git = machine.store().join("sync.git");
    let args = [
        "--git-dir",
        path_text(&sync_git),
        "rev-parse",
        "--show-object-format",
    ];
    git(&args, None, plain)
}

fn assert_published(a: &Machine, a_dir: &Path, b: &Machine, b_dir: &Path, issue: &str, why: &str) {
    let sync = a.cmd(["sync", "--json"]).cwd(a_dir).run();
    assert_eq!(sync.returncode(), 0, "{why}: {}", sync.stderr);
    let claim = a.cmd(["claim", issue, "--json"]).cwd(a_dir).run();
    assert_eq!(claim.returncode(), 0, "{why}, claim: {}", claim.stderr);
    b.cmd(["sync"]).cwd(b_dir).json();
    let shown = b.cmd(["show", issue]).cwd(b_dir).json();
    let shown = shown.expect("bead show prints a list");
    assert_eq!(
        shown[0]["status"].as_str(),
        Some("in_progress"),
        "{why}: the other machine does not see the claim"
    );
}

fn poison(machine: &Machine, plain: &Env) {
    let path = machine.store().join("sync.git");
    let _ = std::fs::remove_dir_all(&path);
    let args = [
        "init",
        "-q",
        "--bare",
        "--object-format=sha256",
        path_text(&path),
    ];
    git(&args, None, plain);
}

#[test]
fn sha256_project_syncs() {
    let sandbox = crate::sandbox();
    let plain = scratch_git_config(&sandbox, "");
    let origin = sandbox.root().join("origin256.git");
    let init = [
        "init",
        "-q",
        "--bare",
        "--object-format=sha256",
        "-b",
        "main",
        path_text(&origin),
    ];
    git(&init, None, &plain);
    let seed = sandbox.root().join("seed-256");
    let made = [
        "init",
        "-q",
        "--object-format=sha256",
        "-b",
        "main",
        path_text(&seed),
    ];
    git(&made, None, &plain);
    let start = ["commit", "-q", "--allow-empty", "-m", "start"];
    git(&start, Some(&seed), &plain);
    let push = ["push", "-q", path_text(&origin), "HEAD:main"];
    git(&push, Some(&seed), &plain);
    let (a, b) = machines(&sandbox, &plain);
    let (a_dir, b_dir) = (sandbox.root().join("a-256"), sandbox.root().join("b-256"));
    for dir in [&a_dir, &b_dir] {
        git(
            &["clone", "-q", path_text(&origin), path_text(dir)],
            None,
            &plain,
        );
        let format = git(&["rev-parse", "--show-object-format"], Some(dir), &plain);
        assert_eq!(format, "sha256", "{}", dir.display());
    }
    a.cmd(["init", "--prefix", "of"]).cwd(&a_dir).json();
    let issue = printed_id(a.cmd(["create", "one"]).cwd(&a_dir).json());
    assert_published(&a, &a_dir, &b, &b_dir, &issue, "SHA-256 project");
}

#[test]
fn sha256_default_with_a_sha1_project_syncs() {
    let sandbox = crate::sandbox();
    let sha256 = "[init]\n\tdefaultObjectFormat = sha256\n";
    let (a, b) = machines(&sandbox, &scratch_git_config(&sandbox, sha256));
    git(&["fetch", "-q", "origin"], Some(a.checkout()), &a.extra);
    a.bead(["init", "--prefix", "of"]);
    let issue = printed_id(a.bead(["create", "one"]));
    let why = "SHA-256 default, SHA-1 project";
    assert_published(&a, a.checkout(), &b, b.checkout(), &issue, why);
}

#[test]
fn sync_git_made_in_the_wrong_format_is_made_again() {
    let sandbox = crate::sandbox();
    let plain = scratch_git_config(&sandbox, "");
    let (a, b) = machines(&sandbox, &plain);
    a.bead(["init", "--prefix", "of"]);
    let issue = printed_id(a.bead(["create", "one"]));
    poison(&a, &plain);
    let first = a.run(["sync", "--json"]);
    assert_eq!(
        first.returncode(),
        0,
        "no journal published yet: {}",
        first.stderr
    );
    assert_eq!(sync_git_format(&a, &plain), "sha1");
    b.bead(["sync"]);
    poison(&b, &plain);
    a.bead(["create", "two"]);
    a.bead(["sync"]);
    let sync = b.run(["sync", "--json"]);
    assert_eq!(
        sync.returncode(),
        0,
        "against a published journal: {}",
        sync.stderr
    );
    assert_eq!(sync_git_format(&b, &plain), "sha1");
    let why = "after a SHA-256 sync.git was left behind";
    assert_published(&a, a.checkout(), &b, b.checkout(), &issue, why);
}
