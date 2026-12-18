use std::io;
use std::sync::Arc;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::Duration;

use beadroll_git::{Cancel, Deadline};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::FileType;
use rustix::io::Errno;

use crate::cli::RunLifetime;

const POLL_SLICE_CAP: Duration = Duration::from_millis(50);
const WORKER_WAIT_SLICE: Duration = Duration::from_millis(25);
const POSIX_PIPE_BUF: usize = 512;

/// Write a single hook notice line to stdout without ever modifying fd 1's `O_NONBLOCK` flag:
/// - `RegularFile`: writes directly.
/// - `Fifo | Socket | CharacterDevice` (including macOS PTYs where a filled queue can still block
///   small writes): polls `POLLOUT` up to `deadline`, then under `RunLifetime::Process` performs a
///   bounded worker write that retries `EAGAIN` via `POLLOUT` and silently abandons output if
///   completion cannot be established before `deadline`. Under `RunLifetime::Embedded`, avoids
///   detaching potentially blocked threads (writing atomically only on `Fifo` <= `PIPE_BUF`).
/// - All other file types or errors: silently skip output.
pub(super) fn write_bounded(
    bytes: &[u8],
    deadline: Deadline,
    cancel: &Arc<Cancel>,
    run_lifetime: RunLifetime,
) {
    if bytes.is_empty() || cancel.check().is_err() || deadline.expired() {
        return;
    }
    let Ok(stat) = rustix::fs::fstat(io::stdout()) else {
        return;
    };
    match FileType::from_raw_mode(stat.st_mode) {
        FileType::RegularFile => write_all_stdout_regular(bytes),
        FileType::Fifo
            if run_lifetime == RunLifetime::Embedded
                && bytes.len() <= POSIX_PIPE_BUF
                && wait_stdout_writable(deadline, cancel) =>
        {
            let _ = rustix::io::write(io::stdout(), bytes);
        }
        FileType::Fifo | FileType::Socket | FileType::CharacterDevice
            if run_lifetime == RunLifetime::Process && wait_stdout_writable(deadline, cancel) =>
        {
            write_via_bounded_worker(bytes, deadline, cancel);
        }
        _ => {}
    }
}

fn wait_stdout_writable(deadline: Deadline, cancel: &Cancel) -> bool {
    let stdout = io::stdout();
    loop {
        if cancel.check().is_err() {
            return false;
        }
        let slice = match deadline.remaining() {
            Some(remaining) if remaining.is_zero() => return false,
            Some(remaining) => remaining.min(POLL_SLICE_CAP),
            None => POLL_SLICE_CAP,
        };
        let timeout = Timespec {
            tv_sec: slice.as_secs() as _,
            tv_nsec: slice.subsec_nanos() as _,
        };
        let mut fds = [PollFd::new(&stdout, PollFlags::OUT)];
        match poll(&mut fds, Some(&timeout)) {
            Ok(0) => continue,
            Ok(_) => {
                let revents = fds[0].revents();
                if revents.intersects(PollFlags::ERR | PollFlags::HUP | PollFlags::NVAL) {
                    return false;
                }
                return revents.contains(PollFlags::OUT);
            }
            Err(Errno::INTR) => continue,
            Err(_) => return false,
        }
    }
}

fn write_via_bounded_worker(bytes: &[u8], deadline: Deadline, cancel: &Arc<Cancel>) {
    if cancel.check().is_err() || deadline.expired() {
        return;
    }
    let payload = bytes.to_vec();
    let worker_cancel = Arc::clone(cancel);
    let (tx, rx) = mpsc::sync_channel::<()>(1);
    let Ok(handle) = std::thread::Builder::new()
        .name("bead-hook-out".to_owned())
        .spawn(move || {
            write_all_stdout_bounded(&payload, deadline, &worker_cancel);
            let _ = tx.send(());
        })
    else {
        return;
    };
    loop {
        if cancel.check().is_err() {
            return;
        }
        let slice = match deadline.remaining() {
            Some(remaining) if remaining.is_zero() => return,
            Some(remaining) => remaining.min(WORKER_WAIT_SLICE),
            None => WORKER_WAIT_SLICE,
        };
        match rx.recv_timeout(slice) {
            Ok(()) | Err(RecvTimeoutError::Disconnected) => {
                let _ = handle.join();
                return;
            }
            Err(RecvTimeoutError::Timeout) => {}
        }
    }
}

fn write_all_stdout_regular(bytes: &[u8]) {
    let stdout = io::stdout();
    let mut written = 0;
    while written < bytes.len() {
        match rustix::io::write(&stdout, &bytes[written..]) {
            Ok(0) => break,
            Ok(n) => written += n,
            Err(Errno::INTR) => {}
            Err(_) => break,
        }
    }
}

fn write_all_stdout_bounded(bytes: &[u8], deadline: Deadline, cancel: &Cancel) {
    let stdout = io::stdout();
    let mut written = 0;
    while written < bytes.len() {
        if cancel.check().is_err() || deadline.expired() {
            break;
        }
        match rustix::io::write(&stdout, &bytes[written..]) {
            Ok(0) => break,
            Ok(n) => written += n,
            Err(Errno::INTR) => {}
            Err(Errno::AGAIN) => {
                if !wait_stdout_writable(deadline, cancel) {
                    break;
                }
            }
            Err(_) => break,
        }
    }
}
