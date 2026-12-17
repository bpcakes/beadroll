use std::process::{Child, Command, Stdio};
use std::time::Duration;

use beadroll_core::text::{is_space, strip};
use beadroll_git::{Env, with_spawn_guard};
use rustix::event::PollFlags;
use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
use rustix::io::{Errno, read};

use super::{PsStep, classify_ps_line};
use crate::error::Error;

const MAX_PS_STDOUT_BYTES: usize = 16 * 1024;
const INITIAL_EXIT_POLL: Duration = Duration::from_millis(1);
const MAX_EXIT_POLL: Duration = Duration::from_millis(10);

pub type EnvPs<'a> = dyn Fn(u32, &Env) -> Result<Option<(i32, String)>, Error> + 'a;

pub fn nearest_harness_in_env(
    parent: u32,
    env: &Env,
    ps: &EnvPs<'_>,
) -> Result<Option<&'static str>, Error> {
    let mut pid = parent;
    for _ in 0..12 {
        env.check()?;
        let Some((status, stdout)) = ps(pid, env)? else {
            env.check()?;
            return Ok(None);
        };
        env.check()?;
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

/// Run `ps -o ppid=,args= -p <pid>` using `env`'s explicit `PATH`, working directory, `Deadline`,
/// and `Cancel` handles. Any cancellation, deadline expiry, or runaway output terminates and
/// reaps the child.
pub fn run_ps_in_env(pid: u32, env: &Env) -> Result<Option<(i32, String)>, Error> {
    env.check()?;

    let mut command = Command::new("ps");
    command
        .args(["-o", "ppid=,args=", "-p", &pid.to_string()])
        .env_clear()
        .current_dir(env.dir().unwrap_or_else(|| std::path::Path::new("/")))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    if let Some(path) = env.var("PATH") {
        command.env("PATH", path);
    }

    let spawned: Result<Option<Child>, Error> = with_spawn_guard(|| {
        // Recheck limits inside the spawn guard so cancellation/expiry while waiting for the
        // mutex never spawns a post-cancellation child.
        env.check()?;
        Ok(command.spawn().ok())
    });
    let Some(child) = spawned? else {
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
    let mut truncated = false;
    loop {
        // Check deadline and cancellation before every read so a continuously readable pipe
        // cannot defeat the absolute deadline.
        env.check()?;
        env.wait_fd(&stdout, PollFlags::IN)?;
        match read(&stdout, &mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if output.len().saturating_add(n) > MAX_PS_STDOUT_BYTES {
                    let take = MAX_PS_STDOUT_BYTES.saturating_sub(output.len());
                    output.extend_from_slice(&buf[..take]);
                    truncated = true;
                    break;
                }
                output.extend_from_slice(&buf[..n]);
            }
            Err(Errno::AGAIN | Errno::INTR) => continue,
            Err(_) => return Ok(None),
        }
    }
    drop(stdout);

    if truncated {
        // Kill and reap runaway/oversized ps immediately, then inspect the 16 KiB prefix so a
        // harness with a huge argv is still recognized, while an inconclusive truncated probe
        // (such as `node` with truncated args or runaway output) fails closed rather than
        // silently falling back to a human handle.
        drop(guard);
        let prefix = String::from_utf8_lossy(&output).into_owned();
        return match classify_ps_line(0, &prefix) {
            PsStep::Found(_) => Ok(Some((0, prefix))),
            PsStep::Parent(_) if !is_node_command(&prefix) => Ok(Some((0, prefix))),
            PsStep::Parent(_) | PsStep::Stop => Err(Error::Config(
                "process inspection output exceeded 16 KiB without identifying a harness; pass --as HANDLE or set BEAD_AGENT"
                    .to_owned(),
            )),
        };
    }

    let status = wait_child_bounded(&mut guard, env)?;
    let code = status.code().unwrap_or(-1);
    Ok(Some((code, String::from_utf8_lossy(&output).into_owned())))
}

fn is_node_command(stdout: &str) -> bool {
    let line = strip(stdout);
    let (_, args) = line.split_once(' ').unwrap_or((line, ""));
    let Some(first) = args.split(is_space).find(|word| !word.is_empty()) else {
        return false;
    };
    first.rsplit('/').next() == Some("node")
}

fn wait_child_bounded(
    guard: &mut ChildGuard,
    env: &Env,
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
        env.check()?;
        env.sleep_for(step)?;
        step = (step * 2).min(MAX_EXIT_POLL);
    }
}
