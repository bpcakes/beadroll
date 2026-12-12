use std::ffi::OsStr;
use std::fs::{File, OpenOptions};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::PathBuf;
use std::process::{Child, Command, ExitStatus, Output};
use std::time::Duration;

use beadroll_test_support::{Drained, Run, drain, exited_within};
use rustix::io::{FdFlags, fcntl_setfd};
use rustix::pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt};

pub(super) fn open() -> (File, File, PathBuf) {
    let master = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY).expect("a pseudo-terminal");
    fcntl_setfd(&master, FdFlags::CLOEXEC).expect("the master closes on exec");
    grantpt(&master).expect("grantpt");
    unlockpt(&master).expect("unlockpt");
    let name = ptsname(&master, Vec::new()).expect("the terminal's name");
    let path = PathBuf::from(OsStr::from_bytes(name.as_bytes()));
    let terminal = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOCTTY)
        .open(&path)
        .unwrap_or_else(|error| panic!("cannot open the terminal {}: {error}", path.display()));
    (File::from(master), terminal, path)
}

#[track_caller]
pub(super) fn wait(child: &mut Child, limit: Duration) -> ExitStatus {
    if let Some(status) = exited_within(child, limit) {
        return status;
    }
    let _ = child.kill();
    let _ = child.wait();
    panic!("process {} did not end within {limit:?}", child.id());
}

#[track_caller]
pub(super) fn capture(mut command: Command, limit: Duration, drain_limit: Duration) -> Output {
    let mut child = command
        .spawn()
        .unwrap_or_else(|error| panic!("cannot start {command:?}: {error}"));
    drop(command);
    let stdout = child.stdout.take().map(drain);
    let stderr = child.stderr.take().map(drain);
    let status = wait(&mut child, limit);
    let read = |stream: Option<Drained>| {
        stream
            .map(|reader| reader.recv_timeout(drain_limit).expect("the pipe closes"))
            .unwrap_or_default()
    };
    Output {
        status,
        stdout: read(stdout),
        stderr: read(stderr),
    }
}

#[track_caller]
pub(super) fn utf8(output: Output) -> Run {
    Run {
        status: output.status,
        stdout: String::from_utf8(output.stdout).expect("bead's output is UTF-8"),
        stderr: String::from_utf8(output.stderr).expect("bead's errors are UTF-8"),
    }
}
