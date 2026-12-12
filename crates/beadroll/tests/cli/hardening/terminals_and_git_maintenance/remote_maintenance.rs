use std::path::{Path, PathBuf};
use std::time::Duration;

use beadroll_test_support::{Machine, Sandbox, alongside, git, within};

use super::{Outcome, converge_and_compare, mixed_ops};

fn setup(sandbox: &Sandbox) -> ([Machine; 3], Vec<String>) {
    let machines = ["a", "b", "c"].map(|name| Machine::new(sandbox, name));
    let a = &machines[0];
    a.bead(["init", "--prefix", "gc"]);
    a.bead(["sync"]);
    let keys = (0..5)
        .map(|i| {
            let created = a.bead(["create", &format!("t{i}")]).expect("an issue");
            created["id"].as_str().expect("an id").to_owned()
        })
        .collect();
    for machine in &machines {
        machine.bead(["sync"]);
    }
    (machines, keys)
}

fn check(machines: &[Machine; 3], origin: &Path, (owner, unexpected): Outcome) {
    assert!(unexpected.is_empty(), "{unexpected:?}");
    let all: Vec<&Machine> = machines.iter().collect();
    let claims = converge_and_compare(&all, origin);
    let mut seen: Vec<(String, String)> = claims["a"]
        .iter()
        .filter(|(_, _, state)| state == "confirmed")
        .map(|(id, owner, _)| {
            let (_, holder) = owner.split_once(':').expect("an owner agent:thread");
            let name = holder.split("-thread").next().expect("a machine name");
            (id.clone(), name.to_owned())
        })
        .collect();
    seen.sort();
    let expected: Vec<(String, String)> = owner.into_iter().collect();
    assert_eq!(seen, expected);
}

struct RemoteGc(PathBuf);

impl RemoteGc {
    fn wait(&self) {
        within(Duration::from_secs(20), || !self.0.join("gc.pid").exists());
    }
}

impl Drop for RemoteGc {
    fn drop(&mut self) {
        self.wait();
    }
}

type Failure = (Vec<&'static str>, String);

fn maintain(remote: &Path, done: &dyn Fn() -> bool) -> Vec<Failure> {
    let mut failures = Vec::new();
    let commands: [&[&'static str]; 3] = [
        &["repack", "-adf", "-q"],
        &["prune-packed"],
        &["gc", "--auto", "--quiet"],
    ];
    while !done() {
        for cmd in commands {
            let out = beadroll_test_support::git_command()
                .arg("--git-dir")
                .arg(remote)
                .args(cmd)
                .output()
                .expect("git starts");
            if !out.status.success() {
                let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
                failures.push((cmd.to_vec(), stderr));
            }
        }
    }
    failures
}

#[test]
fn gc_prune_now_aggressive_after_every_remote_operation() {
    let sandbox = crate::sandbox();
    let (machines, keys) = setup(&sandbox);
    let origin = sandbox.origin();
    let mut gc = || {
        let out = beadroll_test_support::git_command()
            .arg("--git-dir")
            .arg(origin)
            .args(["gc", "--prune=now", "--aggressive", "--quiet"])
            .output()
            .expect("git starts");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    let all: Vec<&Machine> = machines.iter().collect();
    let outcome = mixed_ops(&all, &keys, 60, 7, Some(&mut gc));
    check(&machines, origin, outcome);
}

#[test]
fn repack_and_auto_gc_running_concurrently_with_pushes_and_fetches() {
    let sandbox = crate::sandbox();
    let (machines, keys) = setup(&sandbox);
    let origin = sandbox.origin().to_path_buf();
    let config = [
        "--git-dir",
        origin.to_str().expect("a UTF-8 path"),
        "config",
        "gc.auto",
        "1",
    ];
    git(config, None);
    let remote_gc = RemoteGc(origin.clone());
    let all: Vec<&Machine> = machines.iter().collect();
    let (outcome, failures) = alongside(
        || mixed_ops(&all, &keys, 60, 8, None),
        |done| maintain(&origin, done),
    );
    assert!(failures.is_empty(), "{failures:?}");
    remote_gc.wait();
    check(&machines, &origin, outcome);
}
