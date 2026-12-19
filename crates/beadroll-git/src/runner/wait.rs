use std::io;
use std::os::fd::OwnedFd;
use std::process::{Child, ExitStatus};
use std::sync::atomic::{AtomicUsize, Ordering};

use rustix::event::PollFlags;
use rustix::io::{Errno, retry_on_intr, write};
use rustix::process::{Pid, WaitId, WaitIdOptions, waitid};

use super::{KillScope, Output, ProcessCapture, RunPolicy, finished, seconds};
use crate::cancel::{Deadline, pipe, spawn_guard};
use crate::error::{Error, IoError};

pub(crate) struct Running<'a> {
    capture: ProcessCapture<'a>,
    child: Child,
    waiter_pipe: Option<(OwnedFd, OwnedFd)>,
    reaped: bool,
}

impl<'a> Running<'a> {
    pub(super) fn start(
        capture: ProcessCapture<'a>,
        spawn: impl FnOnce() -> Result<Child, Error>,
    ) -> Result<Self, Error> {
        let policy = &capture.policy;
        policy.limits.check()?;
        let waiter_pipe = if policy.timeout.is_some() || !policy.limits.is_unbounded() {
            Some(pipe()?)
        } else {
            None
        };
        let child = {
            let _spawn = spawn_guard();
            policy.limits.check()?;
            spawn()?
        };
        Ok(Self {
            capture,
            child,
            waiter_pipe,
            reaped: false,
        })
    }

    pub(crate) fn finish(mut self) -> Result<Output, Error> {
        let waiter_pipe = self.waiter_pipe.take();
        let policy = &self.capture.policy;
        let status = wait_for(&mut self.child, &mut self.reaped, policy, waiter_pipe)?;
        finished(
            status,
            &self.capture.stdout,
            &self.capture.stderr,
            policy.tmp,
            policy.limits,
            policy.max_output,
        )
    }
}

impl Drop for Running<'_> {
    fn drop(&mut self) {
        if self.reaped {
            return;
        }
        match self.capture.policy.kill_scope {
            // Signal the process group before reaping the leader so its PGID remains
            // reserved and surviving descendants are terminated even if the leader exited.
            KillScope::ProcessGroup => {
                kill(self.child.id(), KillScope::ProcessGroup);
                let _ = self.child.wait();
            }
            KillScope::Client => {
                if let Ok(None) = self.child.try_wait() {
                    kill(self.child.id(), KillScope::Client);
                    let _ = self.child.wait();
                }
            }
        }
        self.reaped = true;
    }
}

fn is_echild(error: &io::Error) -> bool {
    error.raw_os_error() == Some(libc::ECHILD)
}

fn reap_blocking(child: &mut Child, reaped: &mut bool) -> Result<ExitStatus, Error> {
    match child.wait() {
        Ok(status) => {
            *reaped = true;
            Ok(status)
        }
        Err(error) => {
            if is_echild(&error) {
                *reaped = true;
            }
            Err(Error::Io(IoError::bare(&error)))
        }
    }
}

fn wait_for(
    child: &mut Child,
    reaped: &mut bool,
    policy: &RunPolicy<'_>,
    waiter_pipe: Option<(OwnedFd, OwnedFd)>,
) -> Result<ExitStatus, Error> {
    let io = |error| Error::Io(IoError::bare(&error));
    let local = policy
        .timeout
        .map_or(Deadline::Never, |(duration, _)| Deadline::after(duration));
    let deadline = local.min(policy.limits.deadline);
    if deadline == Deadline::Never && policy.limits.is_unbounded() {
        return reap_blocking(child, reaped);
    }

    policy.limits.check_cancel()?;
    match child.try_wait() {
        Ok(Some(status)) => {
            *reaped = true;
            return Ok(status);
        }
        Ok(None) => {}
        Err(error) => {
            if is_echild(&error) {
                *reaped = true;
            }
            return Err(io(error));
        }
    }
    policy.limits.check()?;
    let (wake, notify) = match waiter_pipe {
        Some(pair) => pair,
        None => pipe()?,
    };
    let pid = Pid::from_child(child);
    let waiter = std::thread::Builder::new()
        .name("process-waiter".into())
        .spawn(move || {
            let polls = AtomicUsize::new(0);
            let result = wait_for_exit_counted(pid, &polls);
            let _ = retry_on_intr(|| write(&notify, &[1]));
            result
        })
        .map_err(io)?;
    let ready = policy.limits.wait_until(deadline, &wake, PollFlags::IN);
    if ready.is_err() {
        kill(child.id(), policy.kill_scope);
    }
    let waited = waiter
        .join()
        .map_err(|_| io(io::Error::other("the process waiter thread is gone")))?;
    if waited == Err(Errno::CHILD) {
        *reaped = true;
    }
    if let Err(Error::DeadlineExceeded) = ready
        && local < policy.limits.deadline
        && let Some((timeout, args)) = policy.timeout
    {
        return Err(Error::Timeout {
            command: super::timeout_command(args),
            seconds: seconds(timeout),
        });
    }
    ready?;
    waited?;
    reap_blocking(child, reaped)
}

fn wait_for_exit_counted(pid: Pid, iterations: &AtomicUsize) -> rustix::io::Result<()> {
    // Keep the pid reserved until the caller has ruled out a racing kill.
    let wait = |flags| retry_on_intr(|| waitid(WaitId::Pid(pid), flags));
    loop {
        iterations.fetch_add(1, Ordering::Release);
        let status = wait(WaitIdOptions::EXITED | WaitIdOptions::NOWAIT)?;
        if status.is_some_and(|s| s.exited() || s.killed() || s.dumped()) {
            return Ok(());
        }
        // Darwin can report a stop even with WEXITED alone. Consume only
        // nonterminal changes, leaving a concurrent exit for Child::wait.
        wait(WaitIdOptions::STOPPED | WaitIdOptions::CONTINUED | WaitIdOptions::NOHANG)?;
    }
}

pub(crate) fn kill(pid: u32, scope: KillScope) {
    let Some(pid) = i32::try_from(pid)
        .ok()
        .and_then(rustix::process::Pid::from_raw)
    else {
        return;
    };
    let signal = rustix::process::Signal::KILL;
    let _ = match scope {
        KillScope::ProcessGroup => rustix::process::kill_process_group(pid, signal),
        KillScope::Client => rustix::process::kill_process(pid, signal),
    };
}

#[cfg(test)]
mod tests {
    use std::process::Command;
    use std::sync::Arc;
    use std::time::Duration;

    use beadroll_test_support::{alongside, wait_until};
    use rustix::process::{Signal, kill_process, test_kill_process};

    use super::*;
    use crate::Cancel;
    use crate::testing::git_script;

    struct KillOnDrop(Option<Pid>);

    impl Drop for KillOnDrop {
        fn drop(&mut self) {
            if let Some(pid) = self.0.take() {
                let _ = kill_process(pid, Signal::KILL);
            }
        }
    }

    fn is_linux_zombie(pid: Pid) -> bool {
        cfg_select! {
            target_os = "linux" => {
                let Ok(stat) = std::fs::read_to_string(format!("/proc/{}/stat", pid.as_raw_nonzero()))
                else {
                    return true;
                };
                stat.rsplit_once(") ")
                    .and_then(|(_, rest)| rest.as_bytes().first())
                    == Some(&b'Z')
            }
            _ => {
                let _ = pid;
                false
            }
        }
    }

    fn is_gone_or_zombie(pid: Pid) -> bool {
        test_kill_process(pid) == Err(Errno::SRCH) || is_linux_zombie(pid)
    }

    #[test]
    fn cancellation_without_a_timeout_honors_the_selected_kill_scope() {
        for scope in [KillScope::Client, KillScope::ProcessGroup] {
            let home = tempfile::tempdir().unwrap();
            let env = git_script(
                home.path(),
                r#"
                /bin/sh -c 'echo $$ > helper; kill -STOP $$; : > resumed' &
                wait
            "#,
            );
            let cancel = Arc::new(Cancel::new().unwrap());
            let env = env.with_deadline(
                Deadline::after(Duration::from_secs(30)),
                Arc::clone(&cancel),
            );
            let helper = || {
                std::fs::read_to_string(home.path().join("helper"))
                    .ok()
                    .and_then(|text| text.trim().parse().ok())
                    .and_then(Pid::from_raw)
            };
            let mut starts = 0;
            let (answer, ()) = alongside(
                || env.git(["push"]).reap(scope).run_on_start(|| starts += 1),
                |finished| {
                    wait_until("git's helper", Duration::from_secs(10), || {
                        finished() || helper().is_some()
                    });
                    cancel.cancel();
                },
            );
            let pid = helper().unwrap();
            let _cleanup = KillOnDrop(Some(pid));
            let resumed = home.path().join("resumed");
            match scope {
                KillScope::Client => {
                    wait_until(
                        "the surviving helper to resume",
                        Duration::from_secs(10),
                        || {
                            // Re-send SIGCONT in case the helper had not yet reached SIGSTOP.
                            let _ = kill_process(pid, Signal::CONT);
                            resumed.exists()
                        },
                    );
                }
                KillScope::ProcessGroup => {
                    wait_until(
                        "the helper to be reaped by process-group kill",
                        Duration::from_secs(10),
                        || is_gone_or_zombie(pid),
                    );
                    assert!(
                        !resumed.exists(),
                        "process-group kill should terminate helper"
                    );
                }
            }
            assert_eq!(starts, 1);
            assert_eq!(answer, Err(Error::Cancelled));
        }
    }

    #[test]
    fn dropping_an_abandoned_group_kills_surviving_helpers_after_leader_exit() {
        let home = tempfile::tempdir().unwrap();
        let env = git_script(
            home.path(),
            r#"
            /bin/sh -c 'echo $$ > helper; kill -STOP $$; : > resumed' &
            while [ ! -f helper ]; do :; done
            exit 0
        "#,
        );
        let helper = || {
            std::fs::read_to_string(home.path().join("helper"))
                .ok()
                .and_then(|text| text.trim().parse().ok())
                .and_then(Pid::from_raw)
        };
        let git = env.git(["probe"]).reap(KillScope::ProcessGroup);
        let running = git.start().unwrap();
        wait_until("leader to spawn helper", Duration::from_secs(10), || {
            helper().is_some()
        });
        let pid = helper().unwrap();
        let _cleanup = KillOnDrop(Some(pid));
        // Wait for the group leader itself to exit (becoming a zombie) before abandoning Running.
        let polls = AtomicUsize::new(0);
        wait_for_exit_counted(Pid::from_child(&running.child), &polls).unwrap();
        drop(running);
        wait_until(
            "the orphaned helper to be killed with its group",
            Duration::from_secs(10),
            || is_gone_or_zombie(pid),
        );
        assert!(!home.path().join("resumed").exists());
    }

    #[test]
    fn the_earlier_of_the_command_and_shared_deadlines_wins() {
        let home = tempfile::tempdir().unwrap();
        let env = git_script(home.path(), "kill -STOP $$");
        let short = Duration::from_secs(1);
        let long = Duration::from_secs(60 * 86400);
        let cancel = Arc::new(Cancel::new().unwrap());
        let shared = env.with_deadline(Deadline::after(short), Arc::clone(&cancel));
        let mut starts = 0;
        let error = shared
            .git(["fetch"])
            .timeout(long)
            .run_on_start(|| starts += 1);
        assert_eq!(error, Err(Error::DeadlineExceeded));
        let local = env.with_deadline(Deadline::after(long), cancel);
        let error = local
            .git(["fetch"])
            .timeout(short)
            .run_on_start(|| starts += 1);
        assert!(matches!(error, Err(Error::Timeout { .. })));
        assert_eq!(starts, 2);
    }

    #[test]
    fn an_already_exited_command_succeeds_even_with_a_zero_timeout() {
        let home = tempfile::tempdir().unwrap();
        let env = git_script(home.path(), "printf 'ok\\n'");
        let mut command = env.command(["--version"]);
        let stdout = tempfile::tempfile_in(home.path()).unwrap();
        let stderr = tempfile::tempfile_in(home.path()).unwrap();
        command
            .stdin(std::process::Stdio::null())
            .stdout(stdout.try_clone().unwrap())
            .stderr(stderr.try_clone().unwrap());
        let mut child = command.spawn().unwrap();
        let pid = Pid::from_child(&child);
        let polls = AtomicUsize::new(0);
        wait_for_exit_counted(pid, &polls).unwrap();
        let git = env.git(["--version"]).timeout(Duration::ZERO);
        let mut reaped = false;
        let policy = git.policy();
        let status = wait_for(&mut child, &mut reaped, &policy, Some(pipe().unwrap())).unwrap();
        assert!(status.success());
        assert!(reaped);

        // Explicit cancellation still wins over an already-exited child on the fast path.
        let mut command = env.command(["--version"]);
        command
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        let mut child = command.spawn().unwrap();
        let polls = AtomicUsize::new(0);
        wait_for_exit_counted(Pid::from_child(&child), &polls).unwrap();
        let cancel = Arc::new(Cancel::new().unwrap());
        cancel.cancel();
        let cancelled = env.with_deadline(Deadline::Never, cancel);
        let git = cancelled.git(["--version"]);
        let mut reaped = false;
        let policy = git.policy();
        assert_eq!(
            wait_for(&mut child, &mut reaped, &policy, Some(pipe().unwrap())),
            Err(Error::Cancelled)
        );
        assert!(!reaped);
        let _ = child.wait();
    }

    #[test]
    fn waiting_on_a_stopped_child_does_not_busy_spin() {
        let home = tempfile::tempdir().unwrap();
        let second = home.path().join("second");
        let mut child = Command::new("/bin/sh")
            .current_dir(home.path())
            .args(["-c", "kill -STOP $$; : > second; kill -STOP $$"])
            .spawn()
            .unwrap();
        let pid = Pid::from_child(&child);
        let mut cleanup = KillOnDrop(Some(pid));
        retry_on_intr(|| {
            waitid(
                WaitId::Pid(pid),
                WaitIdOptions::STOPPED | WaitIdOptions::NOWAIT,
            )
        })
        .unwrap();
        let polls = AtomicUsize::new(0);
        std::thread::scope(|scope| {
            let watcher = scope.spawn(|| wait_for_exit_counted(pid, &polls).unwrap());
            wait_until("watcher to enter waitid", Duration::from_secs(10), || {
                polls.load(Ordering::Acquire) >= 1
            });
            kill_process(pid, Signal::CONT).unwrap();
            wait_until(
                "child to reach second stop",
                Duration::from_secs(10),
                || second.exists(),
            );
            kill(child.id(), KillScope::Client);
            watcher.join().unwrap();
        });
        let _ = child.wait();
        cleanup.0 = None;
        let iterations = polls.load(Ordering::Acquire);
        assert!(iterations <= 8, "wait_for_exit spun {iterations} times");
    }

    #[test]
    fn echild_disarms_drop_cleanup_for_an_externally_reaped_child() {
        let (home, env) = crate::testing::scratch();
        let git = env.git(["--version"]);
        let mut running = git.start().unwrap();
        // Simulate an external reaper consuming the child outside Running.
        let _ = retry_on_intr(|| {
            waitid(
                WaitId::Pid(Pid::from_child(&running.child)),
                WaitIdOptions::EXITED,
            )
        })
        .unwrap();
        let mut reaped = false;
        let result = wait_for(&mut running.child, &mut reaped, &git.policy(), None);
        assert!(matches!(result, Err(Error::Io(_))));
        assert!(reaped, "ECHILD must disarm Drop cleanup");
        running.reaped = true;
        let _ = home;
    }

    #[test]
    fn the_start_callback_follows_spawn_even_when_git_returns_an_error() {
        let (home, env) = crate::testing::scratch();
        let missing = env.with_dir(home.path().join("absent"));
        for timeout in [None, Some(Duration::from_secs(30))] {
            let mut starts = 0;
            let output = env
                .git(["rev-parse", "--verify", "refs/nothing/here"])
                .timeout(timeout)
                .run_on_start(|| starts += 1)
                .unwrap();
            assert!(!output.success());
            assert_eq!(starts, 1);
            let result = missing
                .git(["--version"])
                .timeout(timeout)
                .run_on_start(|| starts += 1);
            assert!(matches!(result, Err(Error::Io(_))));
            assert_eq!(starts, 1);
        }
    }
}
