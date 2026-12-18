use std::io;
use std::os::fd::AsFd;
use std::time::Duration;

use beadroll_core::json::{self, Value};
use beadroll_core::text::strip;
use beadroll_git::{Cancel, Deadline};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::io::Errno;

pub(super) const MAX_STDIN_BYTES: usize = 64 * 1024;
const STDIN_POLL_CAP: Duration = Duration::from_millis(200);
const POLL_SLICE_CAP: Duration = Duration::from_millis(50);
const READ_CHUNK_BYTES: usize = 4096;
const MAX_SESSION_ID_BYTES: usize = 256;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum SessionParse {
    Found(String),
    JsonWithoutSession,
    Incomplete,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StdinPoll {
    Readable,
    Stop,
}

/// Read an optional hook JSON `session_id` from stdin under `min(200 ms, remaining)` without ever
/// mutating shared fd 0 flags. Immediately skips polling when stdin was closed at startup or is a
/// TTY, performs strictly one `rustix::io::read` per `POLLIN` wakeup up to 64 KiB, and stops on
/// `POLLNVAL | POLLERR | POLLHUP` (without `POLLIN`), complete JSON, or deadline expiry.
pub(super) fn read_session_id(deadline: Deadline, cancel: &Cancel) -> Option<String> {
    if crate::sys::stdin_closed() || cancel.check().is_err() || deadline.expired() {
        return None;
    }
    let stdin = io::stdin();
    if rustix::termios::isatty(&stdin) {
        return None;
    }
    let stdin_deadline = deadline.min(Deadline::after(STDIN_POLL_CAP));
    let mut buf = Vec::new();
    let mut chunk = [0u8; READ_CHUNK_BYTES];

    while buf.len() < MAX_STDIN_BYTES {
        match poll_stdin(&stdin, stdin_deadline, cancel) {
            StdinPoll::Stop => break,
            StdinPoll::Readable => {
                let to_read = (MAX_STDIN_BYTES - buf.len()).min(chunk.len());
                match rustix::io::read(&stdin, &mut chunk[..to_read]) {
                    Ok(0) => break,
                    Ok(n) => {
                        buf.extend_from_slice(&chunk[..n]);
                        match parse_session_id(&buf) {
                            SessionParse::Found(id) => return Some(id),
                            SessionParse::JsonWithoutSession => return None,
                            SessionParse::Incomplete => {}
                        }
                    }
                    Err(Errno::INTR) => {}
                    Err(_) => break,
                }
            }
        }
    }

    match parse_session_id(&buf) {
        SessionParse::Found(id) => Some(id),
        SessionParse::JsonWithoutSession | SessionParse::Incomplete => None,
    }
}

fn poll_stdin(fd: &impl AsFd, deadline: Deadline, cancel: &Cancel) -> StdinPoll {
    loop {
        if cancel.check().is_err() {
            return StdinPoll::Stop;
        }
        let Some(remaining) = deadline.remaining() else {
            return StdinPoll::Stop;
        };
        if remaining.is_zero() {
            return StdinPoll::Stop;
        }
        let slice = remaining.min(POLL_SLICE_CAP);
        let timeout = Timespec {
            tv_sec: slice.as_secs() as _,
            tv_nsec: slice.subsec_nanos() as _,
        };
        let mut fds = [PollFd::new(fd, PollFlags::IN)];
        match poll(&mut fds, Some(&timeout)) {
            Ok(0) => continue,
            Ok(_) => {
                let revents = fds[0].revents();
                if revents.intersects(PollFlags::NVAL | PollFlags::ERR) {
                    return StdinPoll::Stop;
                }
                if revents.contains(PollFlags::IN) {
                    return StdinPoll::Readable;
                }
                if revents.contains(PollFlags::HUP) {
                    return StdinPoll::Stop;
                }
                return StdinPoll::Stop;
            }
            Err(Errno::INTR) => continue,
            Err(_) => return StdinPoll::Stop,
        }
    }
}

pub(super) fn validate_session_id(raw: &str) -> Option<String> {
    let trimmed = strip(raw);
    if trimmed.is_empty() || trimmed.len() > MAX_SESSION_ID_BYTES {
        return None;
    }
    if trimmed.bytes().any(|b| b == b'@' || b.is_ascii_control()) {
        return None;
    }
    Some(trimmed.to_owned())
}

pub(super) fn parse_session_id(bytes: &[u8]) -> SessionParse {
    let trimmed = trim_ascii_whitespace(bytes);
    if trimmed.is_empty() {
        return SessionParse::Incomplete;
    }
    if let Some(parsed) = parse_json_value(trimmed) {
        return parsed;
    }
    if let Some(pos) = trimmed.iter().position(|&b| b == b'\n')
        && let Some(parsed) = parse_json_value(trim_ascii_whitespace(&trimmed[..pos]))
    {
        return parsed;
    }
    SessionParse::Incomplete
}

fn parse_json_value(bytes: &[u8]) -> Option<SessionParse> {
    let doc = json::parse(bytes).ok()?;
    let id = doc
        .value
        .get("session_id")
        .and_then(Value::as_str)
        .and_then(validate_session_id);
    Some(match id {
        Some(valid) => SessionParse::Found(valid),
        None => SessionParse::JsonWithoutSession,
    })
}

fn trim_ascii_whitespace(mut bytes: &[u8]) -> &[u8] {
    while let Some((&first, rest)) = bytes.split_first() {
        if first.is_ascii_whitespace() {
            bytes = rest;
        } else {
            break;
        }
    }
    while let Some((&last, rest)) = bytes.split_last() {
        if last.is_ascii_whitespace() {
            bytes = rest;
        } else {
            break;
        }
    }
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_id_parser_handles_complete_partial_multiline_and_invalid_inputs() {
        assert_eq!(
            parse_session_id(br#"{"session_id":"sess-42","event":"prompt"}"#),
            SessionParse::Found("sess-42".to_owned())
        );
        assert_eq!(
            parse_session_id(b"  {\"session_id\": \"abc-123\"}\n"),
            SessionParse::Found("abc-123".to_owned())
        );
        assert_eq!(
            parse_session_id(b"{\"session_id\":\"line-1\"}\n{\"extra\":2}\n"),
            SessionParse::Found("line-1".to_owned())
        );
        assert_eq!(
            parse_session_id(br#"{"hook_event_name":"UserPromptSubmit"}"#),
            SessionParse::JsonWithoutSession
        );
        assert_eq!(
            parse_session_id(br#"{"session_id":123}"#),
            SessionParse::JsonWithoutSession
        );
        assert_eq!(
            parse_session_id(br#"{"session_id":"bad@host"}"#),
            SessionParse::JsonWithoutSession
        );
        assert_eq!(
            parse_session_id(br#"{"session_id":"   "}"#),
            SessionParse::JsonWithoutSession
        );
        assert_eq!(
            parse_session_id(br#"{"session_id":"partial"#),
            SessionParse::Incomplete
        );
        assert_eq!(parse_session_id(b"   "), SessionParse::Incomplete);
    }
}
