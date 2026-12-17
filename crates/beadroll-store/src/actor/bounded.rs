use std::ffi::OsStr;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use beadroll_git::{Cancel, Deadline, Env, with_spawn_guard};
use rustix::event::PollFlags;
use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
use rustix::io::{Errno, read};

use super::{PsStep, classify_ps_line};
use crate::error::Error;

const MAX_PS_STDOUT_BYTES: usize = 16 * 1024;
const INITIAL_EXIT_POLL: Duration = Duration::from_millis(1);
const MAX_EXIT_POLL: Duration = Duration::from_millis(10);

pub type BoundedPs<'a> =
    dyn Fn(u32, Deadline, Option<&Cancel>) -> Result<Option<(i32, String)>, Error> + 'a;

pub type EnvPs<'a> = dyn Fn(u32, &Env) -> Result<Option<(i32, String)>, Error> + 'a;

pub fn nearest_harness_bounded(
    parent: u32,
    deadline: Deadline,
    cancel: Option<&Cancel>,
    ps: &BoundedPs<'_>,
) -> Result<Option<&'static str>, Error> {
    let mut pid = parent;
    for _ in 0..12 {
        check_limits(deadline, cancel)?;
        let Some((status, stdout)) = ps(pid, deadline, cancel)? else {
            return Ok(None);
        };
        match classify_ps_line(status, &stdout) {
            PsStep::Found(harness) => return Ok(Some(harness)),
            PsStep::Parent(next) => pid = next,
            PsStep::Stop => return Ok(None),
        }
    }
    Ok(None)
}

pub fn nearest_harness_in_env(
    parent: u32,
    env: &Env,
    ps: &EnvPs<'_>,
) -> Result<Option<&'static str>, Error> {
    let mut pid = parent;
    for _ in 0..12 {
        env.check()?;
        let Some((status, stdout)) = ps(pid, env)? else {
            return Ok(None);
        };
        match classify_ps_line(status, &stdout) {
            PsStep::Found(harness) => return Ok(Some(harness)),
            PsStep::Parent(next) => pid = next,
            PsStep::Stop => return Ok(None),
        }
    }
    Ok(None)
}

struct ChildGuard(Option<Child>);

impl ChildGuard {
    fn child_mut(&mut self) -> Option<&mut Child> {
        self.0.as_mut()
    }

    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

enum PsLimits<'a> {
    Explicit {
        deadline: Deadline,
        cancel: Option<&'a Cancel>,
    },
    Env(&'a Env),
}

impl PsLimits<'_> {
    fn check(&self) -> Result<(), Error> {
        match *self {
            Self::Explicit { deadline, cancel } => check_limits(deadline, cancel),
            Self::Env(env) => Ok(env.check()?),
        }
    }

    fn wait_fd(&self, fd: &impl std::os::fd::AsFd, interest: PollFlags) -> Result<(), Error> {
        match *self {
            Self::Explicit { deadline, cancel } => Ok(deadline.wait_fd(cancel, fd, interest)?),
            Self::Env(env) => Ok(env.wait_fd(fd, interest)?),
        }
    }

    fn sleep_step(&self, step: Duration) -> Result<(), Error> {
        match *self {
            Self::Explicit { deadline, cancel } => {
                let wake = deadline.min(Deadline::after(step));
                if let Some(cancel) = cancel {
                    cancel.sleep_until(wake)?;
                } else if let Some(remaining) = wake.remaining()
                    && !remaining.is_zero()
                {
                    std::thread::sleep(remaining);
                }
                check_limits(deadline, cancel)
            }
            Self::Env(env) => Ok(env.sleep_for(step)?),
        }
    }
}

/// Run `ps -o ppid=,args= -p <pid>` using `env`'s explicit `PATH`, `Deadline`, and `Cancel`
/// handles. Any cancellation, deadline expiry, or runaway output terminates and reaps the child.
pub fn run_ps_in_env(pid: u32, env: &Env) -> Result<Option<(i32, String)>, Error> {
    run_ps_with(pid, env.var("PATH"), PsLimits::Env(env))
}

/// Run `ps -o ppid=,args= -p <pid>` using an explicit `PATH` while honoring `deadline` and
/// `cancel`. Any cancellation, deadline expiry, or runaway output terminates and reaps the child.
pub fn run_ps_bounded(
    pid: u32,
    path_env: Option<&OsStr>,
    deadline: Deadline,
    cancel: Option<&Cancel>,
) -> Result<Option<(i32, String)>, Error> {
    run_ps_with(pid, path_env, PsLimits::Explicit { deadline, cancel })
}

fn run_ps_with(
    pid: u32,
    path_env: Option<&OsStr>,
    limits: PsLimits<'_>,
) -> Result<Option<(i32, String)>, Error> {
    limits.check()?;

    let mut command = Command::new("ps");
    command
        .args(["-o", "ppid=,args=", "-p", &pid.to_string()])
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    if let Some(path) = path_env {
        command.env("PATH", path);
    }

    let Ok(child) = with_spawn_guard(|| command.spawn()) else {
        return Ok(None);
    };
    let mut guard = ChildGuard(Some(child));
    let Some(stdout) = guard.child_mut().and_then(|child| child.stdout.take()) else {
        return Ok(None);
    };

    let flags = match fcntl_getfl(&stdout) {
        Ok(flags) => flags,
        Err(_) => return Ok(None),
    };
    if fcntl_setfl(&stdout, flags | OFlags::NONBLOCK).is_err() {
        return Ok(None);
    }

    let mut output = Vec::new();
    let mut buf = [0u8; 1024];
    loop {
        // Check deadline and cancellation before every read so a continuously readable pipe
        // cannot defeat the absolute deadline.
        limits.check()?;
        limits.wait_fd(&stdout, PollFlags::IN)?;
        match read(&stdout, &mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if output.len().saturating_add(n) > MAX_PS_STDOUT_BYTES {
                    // Runaway output: drop guard to kill and reap immediately.
                    return Ok(None);
                }
                output.extend_from_slice(&buf[..n]);
            }
            Err(Errno::AGAIN | Errno::INTR) => continue,
            Err(_) => return Ok(None),
        }
    }
    drop(stdout);

    let status = wait_child_bounded(&mut guard, &limits)?;
    let code = status.code().unwrap_or(-1);
    Ok(Some((code, String::from_utf8_lossy(&output).into_owned())))
}

fn wait_child_bounded(
    guard: &mut ChildGuard,
    limits: &PsLimits<'_>,
) -> Result<std::process::ExitStatus, Error> {
    let mut step = INITIAL_EXIT_POLL;
    loop {
        if let Some(child) = guard.child_mut() {
            match child.try_wait() {
                Ok(Some(status)) => {
                    guard.disarm();
                    return Ok(status);
                }
                Ok(None) => {}
                Err(err) => {
                    return Err(beadroll_git::IoError::at(&err, std::path::Path::new("ps")).into());
                }
            }
        }
        limits.check()?;
        limits.sleep_step(step)?;
        step = (step * 2).min(MAX_EXIT_POLL);
    }
}

fn check_limits(deadline: Deadline, cancel: Option<&Cancel>) -> Result<(), Error> {
    if let Some(cancel) = cancel {
        cancel.check()?;
    }
    if deadline.expired() {
        return Err(Error::Timeout);
    }
    Ok(())
}
