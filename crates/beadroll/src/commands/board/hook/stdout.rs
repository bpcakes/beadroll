use std::io;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::Duration;

use beadroll_git::{Cancel, Deadline};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::FileType;
use rustix::io::Errno;

const POLL_SLICE_CAP: Duration = Duration::from_millis(50);
const WORKER_WAIT_SLICE: Duration = Duration::from_millis(25);

/// Write a single hook notice line to stdout without ever modifying fd 1's `O_NONBLOCK` flag:
/// - `RegularFile`: writes directly.
/// - `Fifo | Socket | CharacterDevice` (including macOS PTYs where a filled queue can still block
///   small writes): polls `POLLOUT` up to `deadline`, then performs a bounded worker write that
///   silently abandons output if completion cannot be established before `deadline`.
/// - All other file types or errors: silently skip output.
pub(super) fn write_bounded(bytes: &[u8], deadline: Deadline, cancel: &Cancel) {
    if bytes.is_empty() || cancel.check().is_err() || deadline.expired() {
        return;
    }
    let Ok(stat) = rustix::fs::fstat(io::stdout()) else {
        return;
    };
    match FileType::from_raw_mode(stat.st_mode) {
        FileType::RegularFile => write_all_stdout(bytes),
        FileType::Fifo | FileType::Socket | FileType::CharacterDevice
            if wait_stdout_writable(deadline, cancel) =>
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
        let Some(remaining) = deadline.remaining() else {
            return false;
        };
        if remaining.is_zero() {
            return false;
        }
        let slice = remaining.min(POLL_SLICE_CAP);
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

fn write_via_bounded_worker(bytes: &[u8], deadline: Deadline, cancel: &Cancel) {
    if cancel.check().is_err() || deadline.expired() {
        return;
    }
    let payload = bytes.to_vec();
    let (tx, rx) = mpsc::sync_channel::<()>(1);
    let Ok(handle) = std::thread::Builder::new()
        .name("bead-hook-out".to_owned())
        .spawn(move || {
            write_all_stdout(&payload);
            let _ = tx.send(());
        })
    else {
        return;
    };
    loop {
        if cancel.check().is_err() {
            return;
        }
        let Some(remaining) = deadline.remaining() else {
            return;
        };
        if remaining.is_zero() {
            return;
        }
        match rx.recv_timeout(remaining.min(WORKER_WAIT_SLICE)) {
            Ok(()) | Err(RecvTimeoutError::Disconnected) => {
                let _ = handle.join();
                return;
            }
            Err(RecvTimeoutError::Timeout) => {}
        }
    }
}

fn write_all_stdout(bytes: &[u8]) {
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
