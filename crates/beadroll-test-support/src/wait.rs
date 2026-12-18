use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus};
use std::time::{Duration, Instant};

use crate::{Open, Sandbox, shell_quoted};

pub const GIVE_UP_ON_A_HELD_PUSH: &str = "10";
pub const REMOTE_SETTLES: Duration = Duration::from_secs(20);

// A single hold can span the initial push, a fence and subsequent commands.
const HOLD_LIMIT: Duration = Duration::from_secs(90);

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

fn shell_wait_for(file: &Path) -> String {
    assert!(
        file.is_absolute(),
        "a release signal file must be an absolute path, not {}",
        file.display()
    );
    format!(
        "n=0\nwhile [ ! -f {} ] && [ -d {} ] && [ \"$n\" -lt {} ]; do sleep 0.05; n=$((n+1)); done",
        shell_quoted(file),
        shell_quoted(file.parent().expect("the signal file's directory")),
        HOLD_LIMIT.as_millis().div_ceil(50),
    )
}

impl Open {
    pub fn shell_wait(&self) -> String {
        shell_wait_for(&self.0)
    }
}

pub enum LaterPushes {
    Proceed,
    WaitForUpdate,
    WaitForRelease,
}

pub struct HeldPush {
    hooks: Vec<PathBuf>,
    pub started: PathBuf,
    pub finished: PathBuf,
    release: Open,
}

impl HeldPush {
    pub fn stalled(&self) -> bool {
        self.started.exists() && !self.finished.exists()
    }

    pub fn uninstall(self) {
        for hook in self.hooks {
            std::fs::remove_file(hook).expect("remove the push hook");
        }
    }

    pub fn release(&self) {
        std::fs::write(&self.release.0, b"").expect("release the first push");
    }
}

// An unrelated process may have non-UTF-8 arguments. On macOS a regular
// expression over the process table can then fail before it finds our push.
fn matching_processes(listing: &[u8], root: &str) -> Vec<String> {
    String::from_utf8_lossy(listing)
        .lines()
        .filter(|row| row.contains(root))
        .map(str::to_owned)
        .collect()
}

impl Sandbox {
    pub fn hold_first_push(&self) -> HeldPush {
        self.hold_pushes(LaterPushes::Proceed)
    }

    pub fn hold_pushes(&self, later: LaterPushes) -> HeldPush {
        self.hold_receive("pre-receive", "", later)
    }

    pub fn hold_first_receive(&self, hook: &str, before_wait: &str) -> HeldPush {
        self.hold_receive(hook, before_wait, LaterPushes::Proceed)
    }

    fn hold_receive(&self, hook: &str, before_wait: &str, later: LaterPushes) -> HeldPush {
        let signals = tempfile::tempdir_in(self.root())
            .expect("push signals")
            .keep();
        let started = signals.join("started");
        let finished = signals.join("finished");
        let release = signals.join("release");
        let mut hooks = Vec::new();
        let first = format!("mkdir {} 2>/dev/null", shell_quoted(signals.join("first")));
        let (enter, follow) = match later {
            LaterPushes::Proceed => (first, String::new()),
            LaterPushes::WaitForRelease => (String::from("true"), String::new()),
            LaterPushes::WaitForUpdate => {
                let updated = signals.join("updated");
                // A timed-out client may disconnect before post-receive runs.
                hooks.push(self.timed_hook(
                    "reference-transaction",
                    &format!(
                        "if [ \"$1\" = committed ]; then : > {}; fi\n",
                        shell_quoted(&updated)
                    ),
                ));
                (first, shell_wait_for(&updated))
            }
        };
        let script = format!(
            r#"if {enter}; then
  {before_wait}
  : > {}
  {}
  : > {}
  exit 0
fi
{follow}
exit 0
"#,
            shell_quoted(&started),
            shell_wait_for(&release),
            shell_quoted(&finished)
        );
        hooks.push(self.timed_hook(hook, &script));
        HeldPush {
            hooks,
            started,
            finished,
            release: Open(release),
        }
    }

    pub fn running_processes(&self) -> Vec<String> {
        let listing = Command::new("ps")
            .args(["-eww", "-o", "pid=,stat=,args="])
            .output()
            .expect("ps runs");
        assert!(
            listing.status.success(),
            "ps failed with {}",
            listing.status
        );
        matching_processes(&listing.stdout, &self.root().to_string_lossy())
    }

    pub fn receive_pack_running(&self) -> bool {
        let origin = self.origin().to_string_lossy();
        self.running_processes().iter().any(|row| {
            row.split_once("receive-pack")
                .is_some_and(|(_, args)| args.contains(origin.as_ref()))
        })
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
    #[should_panic(expected = "a release signal file must be an absolute path")]
    fn shell_wait_rejects_relative_signal_paths() {
        let _ = shell_wait_for(Path::new("release"));
    }

    #[test]
    fn non_utf8_arguments_do_not_hide_a_receiver_in_the_process_list() {
        let listing = b"1 S other \xff\n2 S git-receive-pack /tmp/a[1]/origin.git\n3 S git-receive-pack /tmp/a1/origin.git\n";
        assert_eq!(
            matching_processes(listing, "/tmp/a[1]"),
            ["2 S git-receive-pack /tmp/a[1]/origin.git"]
        );
    }

    #[test]
    fn a_push_held_at_the_remote_is_running_until_its_hook_returns() {
        let this = std::env::current_exe().expect("the running test's own executable");
        let sandbox = Sandbox::selecting(this, None);
        assert!(!sandbox.receive_pack_running());
        let held = sandbox.hold_pushes(LaterPushes::WaitForUpdate);
        let updated = held.started.with_file_name("updated");
        for signal in ["first", "started", "release", "finished", "updated"] {
            assert!(!held.started.with_file_name(signal).exists(), "{signal}");
        }
        let seed = sandbox.clone("seed", None);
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
        assert!(held.stalled());
        assert!(!updated.exists());
        assert!(sandbox.receive_pack_running());
        held.release();
        sandbox.await_remote_settled();
        assert!(push.wait().expect("git push ends").success());
        assert!(sandbox.running_processes().is_empty());
        assert!(held.finished.exists());
        assert!(updated.exists());
        held.uninstall();
        for name in ["pre-receive", "reference-transaction"] {
            assert!(!sandbox.origin().join("hooks").join(name).exists());
        }
    }
}
