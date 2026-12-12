use std::path::PathBuf;
use std::process::{Child, Command, ExitStatus};
use std::time::{Duration, Instant};

use crate::{Open, Sandbox, executable, shell_quoted};

pub const REMOTE_SETTLES: Duration = Duration::from_secs(20);

pub fn wait_until(what: &str, limit: Duration, done: impl FnMut() -> bool) {
    assert!(within(limit, done), "waited {limit:?} for {what}, in vain");
}

pub fn within(limit: Duration, mut done: impl FnMut() -> bool) -> bool {
    poll_until(Instant::now() + limit, Duration::from_millis(10), || {
        done().then_some(())
    })
    .is_some()
}

pub(crate) fn poll_until<T>(
    deadline: Instant,
    interval: Duration,
    mut poll: impl FnMut() -> Option<T>,
) -> Option<T> {
    loop {
        if let Some(value) = poll() {
            return Some(value);
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(interval);
    }
}

pub fn exited_within(child: &mut Child, limit: Duration) -> Option<ExitStatus> {
    poll_until(Instant::now() + limit, Duration::from_millis(10), || {
        child.try_wait().expect("the child's status")
    })
}

pub struct HeldPush {
    pub started: PathBuf,
    pub finished: PathBuf,
    release: Open,
}

impl HeldPush {
    pub fn release(&self) {
        std::fs::write(&self.release.0, b"").expect("release the first push");
    }
}

impl Sandbox {
    pub fn hold_first_push(&self) -> HeldPush {
        let started = self.root().join("first-hook");
        let finished = self.root().join("hook-finished");
        let release = self.root().join("release-first-hook");
        let hook = self.origin().join("hooks").join("pre-receive");
        let script = format!(
            "#!/bin/sh\nif mkdir {} 2>/dev/null; then\n n=0\n while [ ! -f {} ] && [ \"$n\" -lt 1200 ]; \
             do sleep .05; n=$((n+1)); done\n touch {}\nfi\nexit 0\n",
            shell_quoted(&started),
            shell_quoted(&release),
            shell_quoted(&finished)
        );
        executable(&hook, script);
        HeldPush {
            started,
            finished,
            release: Open(release),
        }
    }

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
        let held = sandbox.hold_first_push();
        let seed = sandbox.root().join("seed");
        crate::git(
            crate::GIT_IDENTITY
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
            held.started.exists()
        });
        assert!(sandbox.receive_pack_running());
        held.release();
        sandbox.await_remote_settled();
        assert!(push.wait().expect("git push ends").success());
        assert!(held.finished.exists());
    }
}
