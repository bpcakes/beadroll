use std::io;
use std::os::fd::AsFd;
use std::path::PathBuf;
use std::time::Duration;

use beadroll_core::json::{self, Value};
use beadroll_core::text::strip;
use beadroll_git::{Cancel, Deadline};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::io::Errno;

use super::BoardAgent;

pub(super) const MAX_STDIN_BYTES: usize = 64 * 1024;
const STDIN_POLL_CAP: Duration = Duration::from_millis(200);
const POLL_SLICE_CAP: Duration = Duration::from_millis(50);
const READ_CHUNK_BYTES: usize = 4096;
const MAX_SESSION_ID_BYTES: usize = 256;
const MAX_CWD_BYTES: usize = 4096;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct HookStdinPayload {
    pub(super) session_id: Option<String>,
    pub(super) cwd: Option<PathBuf>,
    pub(super) skip_turn: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum HookStdinParse {
    Complete(HookStdinPayload),
    Incomplete,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StdinPoll {
    Readable,
    Stop,
}

/// Read an optional hook JSON payload from stdin under `min(200 ms, remaining)` without ever
/// mutating shared fd 0 flags. Immediately skips polling when stdin was closed at startup or is a
/// TTY, performs strictly one `rustix::io::read` per `POLLIN` wakeup up to 64 KiB, and stops on
/// `POLLNVAL | POLLERR | POLLHUP` (without `POLLIN`), complete JSON, or deadline expiry.
pub(super) fn read_hook_input(
    agent: BoardAgent,
    deadline: Deadline,
    cancel: &Cancel,
) -> HookStdinPayload {
    if crate::sys::stdin_closed() || cancel.check().is_err() || deadline.expired() {
        return HookStdinPayload::default();
    }
    let stdin = io::stdin();
    if rustix::termios::isatty(&stdin) {
        return HookStdinPayload::default();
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
                        if let HookStdinParse::Complete(payload) = parse_hook_input(agent, &buf) {
                            return payload;
                        }
                    }
                    Err(Errno::INTR | Errno::AGAIN) => {}
                    Err(_) => break,
                }
            }
        }
    }

    match parse_hook_input(agent, &buf) {
        HookStdinParse::Complete(payload) => payload,
        HookStdinParse::Incomplete => HookStdinPayload::default(),
    }
}

fn poll_stdin(fd: &impl AsFd, deadline: Deadline, cancel: &Cancel) -> StdinPoll {
    loop {
        if cancel.check().is_err() {
            return StdinPoll::Stop;
        }
        let slice = match deadline.remaining() {
            Some(remaining) if remaining.is_zero() => return StdinPoll::Stop,
            Some(remaining) => remaining.min(POLL_SLICE_CAP),
            None => POLL_SLICE_CAP,
        };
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

fn validate_cwd(raw: &str) -> Option<PathBuf> {
    if raw.is_empty()
        || raw.len() > MAX_CWD_BYTES
        || raw.bytes().any(|b| b == 0 || b.is_ascii_control())
    {
        return None;
    }
    Some(PathBuf::from(raw))
}

fn parse_hook_input(agent: BoardAgent, bytes: &[u8]) -> HookStdinParse {
    let trimmed = trim_ascii_whitespace(bytes);
    if trimmed.is_empty() {
        return HookStdinParse::Incomplete;
    }
    if let Some(parsed) = parse_json_value(agent, trimmed) {
        return HookStdinParse::Complete(parsed);
    }
    if let Some(pos) = trimmed.iter().position(|&b| b == b'\n')
        && let Some(parsed) = parse_json_value(agent, trim_ascii_whitespace(&trimmed[..pos]))
    {
        return HookStdinParse::Complete(parsed);
    }
    HookStdinParse::Incomplete
}

fn first_valid_session(value: &Value, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|key| {
        value
            .get(key)
            .and_then(Value::as_str)
            .and_then(validate_session_id)
    })
}

fn first_valid_array_cwd(value: &Value, key: &str) -> Option<PathBuf> {
    value.get(key).and_then(Value::as_array).and_then(|arr| {
        arr.iter()
            .find_map(|item| item.as_str().and_then(validate_cwd))
    })
}

fn valid_str_cwd(value: &Value, key: &str) -> Option<PathBuf> {
    value
        .get(key)
        .and_then(Value::as_str)
        .and_then(validate_cwd)
}

fn parse_json_value(agent: BoardAgent, bytes: &[u8]) -> Option<HookStdinPayload> {
    let doc = json::parse(bytes).ok()?;
    let val = &doc.value;
    let skip_turn = agent == BoardAgent::Antigravity
        && val
            .get("invocationNum")
            .and_then(Value::as_i64)
            .is_some_and(|num| num != 0);
    let session_keys: &[&str] = match agent {
        BoardAgent::Antigravity => &["rootConversationId", "conversationId", "session_id"],
        BoardAgent::Cursor => &["conversation_id", "session_id"],
        BoardAgent::Claude | BoardAgent::Codex => &["session_id"],
    };
    let session_id = first_valid_session(val, session_keys);
    let cwd = match agent {
        BoardAgent::Antigravity => {
            valid_str_cwd(val, "cwd").or_else(|| first_valid_array_cwd(val, "workspacePaths"))
        }
        BoardAgent::Cursor => {
            first_valid_array_cwd(val, "workspace_roots").or_else(|| valid_str_cwd(val, "cwd"))
        }
        BoardAgent::Claude | BoardAgent::Codex => valid_str_cwd(val, "cwd"),
    };
    Some(HookStdinPayload {
        session_id,
        cwd,
        skip_turn,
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
    fn hook_stdin_parser_handles_claude_codex_cursor_and_antigravity_payloads() {
        assert_eq!(
            parse_hook_input(
                BoardAgent::Claude,
                br#"{"session_id":"sess-42","event":"prompt"}"#
            ),
            HookStdinParse::Complete(HookStdinPayload {
                session_id: Some("sess-42".to_owned()),
                cwd: None,
                skip_turn: false,
            })
        );
        assert_eq!(
            parse_hook_input(
                BoardAgent::Codex,
                b"{\"session_id\":\"line-1\"}\n{\"extra\":2}\n"
            ),
            HookStdinParse::Complete(HookStdinPayload {
                session_id: Some("line-1".to_owned()),
                cwd: None,
                skip_turn: false,
            })
        );
        assert_eq!(
            parse_hook_input(
                BoardAgent::Cursor,
                br#"{"conversation_id":"cur-9","workspace_roots":["/tmp/repo"]}"#
            ),
            HookStdinParse::Complete(HookStdinPayload {
                session_id: Some("cur-9".to_owned()),
                cwd: Some(PathBuf::from("/tmp/repo")),
                skip_turn: false,
            })
        );
        assert_eq!(
            parse_hook_input(
                BoardAgent::Antigravity,
                br#"{"conversationId":"conv-1","invocationNum":0,"cwd":"/tmp/work"}"#
            ),
            HookStdinParse::Complete(HookStdinPayload {
                session_id: Some("conv-1".to_owned()),
                cwd: Some(PathBuf::from("/tmp/work")),
                skip_turn: false,
            })
        );
        assert_eq!(
            parse_hook_input(
                BoardAgent::Antigravity,
                br#"{"conversationId":"conv-1","invocationNum":2,"cwd":"/tmp/work"}"#
            ),
            HookStdinParse::Complete(HookStdinPayload {
                session_id: Some("conv-1".to_owned()),
                cwd: Some(PathBuf::from("/tmp/work")),
                skip_turn: true,
            })
        );
        assert_eq!(
            parse_hook_input(BoardAgent::Claude, br#"{"session_id":"bad@host"}"#),
            HookStdinParse::Complete(HookStdinPayload::default())
        );
        assert_eq!(
            parse_hook_input(BoardAgent::Claude, br#"{"session_id":"partial"#),
            HookStdinParse::Incomplete
        );
        assert_eq!(
            parse_hook_input(BoardAgent::Claude, b"   "),
            HookStdinParse::Incomplete
        );
    }
}
