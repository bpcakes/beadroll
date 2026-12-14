use std::io;
use std::process::{Child, Command, ExitStatus};
use std::sync::mpsc;
use std::time::Duration;

use super::{KillScope, spawn_error};
use crate::error::{Error, IoError};

fn spawn(mut command: Command, started: impl FnOnce()) -> Result<Child, Error> {
    let child = command.spawn().map_err(|e| spawn_error(&command, &e))?;
    started();
    Ok(child)
}

pub(super) fn wait_for(
    command: Command,
    timeout: Option<Duration>,
    kill_scope: KillScope,
    started: impl FnOnce(),
) -> Result<Option<ExitStatus>, Error> {
    let Some(limit) = timeout else {
        return spawn(command, started)?
            .wait()
            .map(Some)
            .map_err(|e| Error::Io(IoError::bare(&e)));
    };
    let (give, child_slot) = mpsc::channel::<Child>();
    let (tell, done) = mpsc::channel::<io::Result<ExitStatus>>();
    let waiter = std::thread::Builder::new()
        .name("git-waiter".into())
        .spawn(move || {
            if let Ok(mut child) = child_slot.recv() {
                let _ = tell.send(child.wait());
            }
        })
        .map_err(|e| Error::Io(IoError::bare(&e)))?;
    let child = match spawn(command, started) {
        Ok(child) => child,
        Err(error) => {
            drop(give);
            let _ = waiter.join();
            return Err(error);
        }
    };
    let pid = child.id();
    if give.send(child).is_err() {
        return Err(Error::Io(IoError::bare(&io::Error::other(
            "the git waiter thread is gone",
        ))));
    }
    let status = match done.recv_timeout(limit) {
        Ok(status) => Ok(status),
        Err(mpsc::RecvTimeoutError::Disconnected) => Err(mpsc::RecvError),
        Err(mpsc::RecvTimeoutError::Timeout) => {
            kill(pid, kill_scope);
            let _ = done.recv();
            let _ = waiter.join();
            return Ok(None);
        }
    };
    let _ = waiter.join();
    let status = status.map_err(|_| {
        Error::Io(IoError::bare(&io::Error::other(
            "the git waiter thread is gone",
        )))
    })?;
    status.map(Some).map_err(|e| Error::Io(IoError::bare(&e)))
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
    use super::*;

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
