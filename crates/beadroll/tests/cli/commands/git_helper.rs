use std::path::PathBuf;
use std::time::Duration;

use beadroll_test_support::{Open, git, shell_quoted, timed_script, within};
use rustix::process::{Pid, Signal, kill_process, test_kill_process};

use super::fixtures::machine;

fn alive(pid: i32) -> bool {
    Pid::from_raw(pid).is_some_and(|pid| test_kill_process(pid).is_ok())
}

#[test]
fn timeout_reaps_the_git_helper() {
    let sandbox = crate::sandbox();
    let exec_path = PathBuf::from(git(["--exec-path"], None).trim());
    let fake = sandbox.root().join("git-exec");
    std::fs::create_dir(&fake).unwrap();
    for entry in std::fs::read_dir(&exec_path).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name();
        if name != "git-upload-pack" && name != "git-receive-pack" {
            std::os::unix::fs::symlink(entry.path(), fake.join(name)).unwrap();
        }
    }
    let log = sandbox.root().join("helper-pids");
    std::fs::write(&log, "").unwrap();
    let release = Open(sandbox.root().join("release-helper"));
    for name in ["git-upload-pack", "git-receive-pack"] {
        let body = format!(
            "echo $$ >> {}\n{}\nexec {} \"$@\"\n",
            shell_quoted(&log),
            release.shell_wait(),
            shell_quoted(exec_path.join(name))
        );
        timed_script(&fake.join(name), &body);
    }
    assert!(std::fs::read(&log).unwrap().is_empty());
    let machine = machine(&sandbox, "helper-timeout");
    machine.bead(["create", "one"]);
    let proc = machine
        .cmd(["sync"])
        .env("BEAD_NET_TIMEOUT", crate::GIVE_UP_ON_A_HELD_PUSH)
        .env("GIT_EXEC_PATH", &fake)
        .run_json();
    assert_ne!(proc.returncode(), 0, "{}", proc.stdout);
    assert!(!proc.crashed(), "{}", proc.stderr);
    let pids: Vec<i32> = std::fs::read_to_string(&log)
        .unwrap()
        .split_whitespace()
        .map(|line| line.parse().unwrap())
        .collect();
    assert!(!pids.is_empty(), "no git helper started: {proc:?}");
    within(Duration::from_secs(10), || {
        !pids.iter().any(|pid| alive(*pid))
    });
    let survivors: Vec<i32> = pids.into_iter().filter(|pid| alive(*pid)).collect();
    for pid in &survivors {
        if let Some(pid) = Pid::from_raw(*pid) {
            let _ = kill_process(pid, Signal::KILL);
        }
    }
    assert_eq!(survivors, Vec::<i32>::new());
}
