use std::io;
use std::time::Duration;

use beadroll_git::{Deadline, Env};
use rustix::event::PollFlags;
use rustix::io::Errno;

const MAX_STDIN_BYTES: usize = 64 * 1024;
const STDIN_POLL_CAP: Duration = Duration::from_millis(200);
const READ_CHUNK_BYTES: usize = 4096;

pub(crate) fn read_hook_input<T>(env: &Env, parse: impl Fn(&[u8]) -> Option<T>) -> Option<T> {
    if crate::sys::stdin_closed() || env.check().is_err() {
        return None;
    }
    let stdin = io::stdin();
    if rustix::termios::isatty(&stdin) {
        return None;
    }
    let limits = env.tighten_limits(Deadline::after(STDIN_POLL_CAP), None);
    let mut buf = Vec::new();
    let mut chunk = [0u8; READ_CHUNK_BYTES];
    while buf.len() < MAX_STDIN_BYTES {
        limits.check().ok()?;
        let ready = limits.wait_fd_events(&stdin, PollFlags::IN).ok()?;
        // A pipe may still have readable data after hangup. Read once per wake without
        // changing O_NONBLOCK on the shared descriptor.
        if !ready.contains(PollFlags::IN) || ready.intersects(PollFlags::ERR | PollFlags::NVAL) {
            break;
        }
        let to_read = (MAX_STDIN_BYTES - buf.len()).min(chunk.len());
        match rustix::io::read(&stdin, &mut chunk[..to_read]) {
            Ok(0) => break,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if let Some(payload) = parse(&buf) {
                    return Some(payload);
                }
            }
            Err(Errno::INTR | Errno::AGAIN) => {}
            Err(_) => break,
        }
    }
    None
}
