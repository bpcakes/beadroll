use std::ffi::OsString;
use std::path::PathBuf;
use std::time::Instant;

use beadroll_test_support::{Machine, executable};
use rustix::process::{Pid, Signal, kill_process};

const SSH_SCRIPT: &str = r#"#!/bin/sh
if [ "$1" = "-G" ]; then exit 1; fi
for last; do :; done
case "$last" in
  git-receive-pack*) (sleep "$HELPER_BG_SECONDS") & echo "$!" >> "$HELPER_PIDS"; eval "exec $last" ;;
  git-upload-pack*) eval "exec $last" ;;
esac
exit 2
"#;

const HELD: &str = "30";

const HELD_PAST: &str = "10";

struct Helpers(PathBuf);

impl Drop for Helpers {
    fn drop(&mut self) {
        let pids = std::fs::read_to_string(&self.0).unwrap_or_default();
        for pid in pids.split_whitespace() {
            if let Some(pid) = pid.parse().ok().and_then(Pid::from_raw) {
                let _ = kill_process(pid, Signal::KILL);
            }
        }
    }
}

#[test]
fn finished_push_is_not_reported_unanswered_when_a_helper_keeps_stderr() {
    let sandbox = crate::sandbox();
    let pids = sandbox.root().join("helper-pids");
    std::fs::write(&pids, "").unwrap();
    let _helpers = Helpers(pids.clone());
    let ssh = sandbox.root().join("ssh.sh");
    executable(&ssh, SSH_SCRIPT);
    let config = sandbox.root().join("empty.gitconfig");
    std::fs::write(&config, "").unwrap();
    let mut a = Machine::new(&sandbox, "publisher");
    let remote = format!("ssh://fakehost{}", sandbox.origin().display());
    let extra: [(&str, OsString); 7] = [
        ("GIT_CONFIG_GLOBAL", config.into_os_string()),
        ("GIT_CONFIG_NOSYSTEM", "1".into()),
        ("GIT_SSH_COMMAND", ssh.into_os_string()),
        ("HELPER_PIDS", pids.into_os_string()),
        ("HELPER_BG_SECONDS", "0".into()),
        ("BEAD_NET_TIMEOUT", HELD_PAST.into()),
        ("BEAD_REMOTE", remote.into()),
    ];
    a.extra
        .extend(extra.into_iter().map(|(key, value)| (key.into(), value)));
    a.bead(["init", "--prefix", "ex"]);
    let created = a.bead(["create", "one"]).expect("bead printed a result");
    let key = created["id"].as_str().expect("an id");
    a.bead(["sync"]);
    a.bead(["comments", "add", key, "publish me", "--offline"]);
    a.extra.insert("HELPER_BG_SECONDS".into(), HELD.into());
    let before = sandbox.remote_journal();
    let started = Instant::now();
    let synced = a.run(["sync", "--json"]);
    let took = started.elapsed();
    assert_ne!(
        sandbox.remote_journal(),
        before,
        "the push did not reach the remote"
    );
    assert_eq!(
        synced.returncode(),
        0,
        "git finished and the remote applied the push, but after {:.1}s bead said: {}",
        took.as_secs_f64(),
        synced.stderr.trim()
    );
}
