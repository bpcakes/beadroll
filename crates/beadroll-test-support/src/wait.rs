use std::process::{Child, Command, ExitStatus};
use std::time::{Duration, Instant};

use crate::Sandbox;

pub const REMOTE_SETTLES: Duration = Duration::from_secs(20);

pub fn wait_until(what: &str, limit: Duration, done: impl FnMut() -> bool) {
    assert!(within(limit, done), "waited {limit:?} for {what}, in vain");
}

pub fn within(limit: Duration, mut done: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + limit;
    loop {
        if done() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

pub fn exited_within(child: &mut Child, limit: Duration) -> Option<ExitStatus> {
    let mut ended = None;
    within(limit, || {
        ended = child.try_wait().expect("the child's status");
        ended.is_some()
    });
    ended
}

impl Sandbox {
    pub fn receive_pack_running(&self) -> bool {
        let pattern = format!("receive-pack.*{}", self.origin().display());
        let found = Command::new("pgrep")
            .args(["-f", &pattern])
            .output()
            .expect("pgrep runs");
        !String::from_utf8_lossy(&found.stdout).trim().is_empty()
    }

    pub fn await_remote_settled(&self) {
        wait_until(
            "the remote's receive-packs to finish",
            REMOTE_SETTLES,
            || !self.receive_pack_running(),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_condition_that_holds_returns_at_once() {
        let started = Instant::now();
        wait_until("nothing", Duration::from_secs(5), || true);
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    #[should_panic(expected = "waited 50ms for the impossible, in vain")]
    fn a_condition_that_never_holds_fails_the_test_naming_it() {
        wait_until("the impossible", Duration::from_millis(50), || false);
    }

    #[test]
    fn a_push_held_at_the_remote_is_running_until_its_hook_returns() {
        let this = std::env::current_exe().expect("the running test's own executable");
        let sandbox = Sandbox::selecting(this, None);
        assert!(!sandbox.receive_pack_running());
        let release = sandbox.root().join("release");
        let hook = sandbox.origin().join("hooks").join("pre-receive");
        let script = format!(
            "#!/bin/sh\nwhile [ ! -f '{}' ]; do sleep 0.05; done\nexit 0\n",
            release.display()
        );
        crate::executable(&hook, script);
        let seed = sandbox.root().join("seed");
        let identity = ["-c", "user.name=t", "-c", "user.email=t@example.invalid"];
        crate::git(
            identity
                .into_iter()
                .chain(["commit", "-q", "--allow-empty", "-m", "held"]),
            Some(&seed),
        );
        let mut push = crate::git_command()
            .args(["push", "-q", "origin", "HEAD:main"])
            .current_dir(&seed)
            .spawn()
            .expect("git push starts");
        wait_until("the push to reach the hook", REMOTE_SETTLES, || {
            sandbox.receive_pack_running()
        });
        std::fs::write(&release, b"").expect("the release");
        sandbox.await_remote_settled();
        assert!(push.wait().expect("git push ends").success());
    }
}
