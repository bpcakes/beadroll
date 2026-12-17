use std::ffi::OsStr;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use beadroll_git::{Cancel, Deadline};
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

/// Run `ps -o ppid=,args= -p <pid>` using an explicit `PATH` while honoring `deadline` and
/// `cancel`. Any cancellation or deadline expiry terminates and reaps the child before returning.
pub fn run_ps_bounded(
    pid: u32,
    path_env: Option<&OsStr>,
    deadline: Deadline,
    cancel: Option<&Cancel>,
) -> Result<Option<(i32, String)>, Error> {
    check_limits(deadline, cancel)?;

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

    let Ok(child) = command.spawn() else {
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
        deadline.wait_fd(cancel, &stdout, PollFlags::IN)?;
        match read(&stdout, &mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if output.len() < MAX_PS_STDOUT_BYTES {
                    let take = n.min(MAX_PS_STDOUT_BYTES - output.len());
                    output.extend_from_slice(&buf[..take]);
                }
            }
            Err(Errno::AGAIN | Errno::INTR) => continue,
            Err(_) => return Ok(None),
        }
    }
    drop(stdout);

    let status = wait_child_bounded(&mut guard, deadline, cancel)?;
    let code = status.code().unwrap_or(-1);
    Ok(Some((code, String::from_utf8_lossy(&output).into_owned())))
}

fn wait_child_bounded(
    guard: &mut ChildGuard,
    deadline: Deadline,
    cancel: Option<&Cancel>,
) -> Result<std::process::ExitStatus, Error> {
    let mut step = INITIAL_EXIT_POLL;
    loop {
        if let Some(cancel) = cancel {
            cancel.check()?;
        }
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
        if deadline.expired() {
            return Err(Error::Timeout);
        }
        let wake = deadline.min(Deadline::after(step));
        if let Some(cancel) = cancel {
            cancel.sleep_until(wake)?;
        } else if let Some(remaining) = wake.remaining()
            && !remaining.is_zero()
        {
            std::thread::sleep(remaining);
        }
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
