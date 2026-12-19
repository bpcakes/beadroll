use std::path::PathBuf;

use beadroll_core::json::{self, Value};
use beadroll_core::text::strip;

use super::BoardAgent;

const MAX_SESSION_ID_BYTES: usize = 256;
const MAX_CWD_BYTES: usize = 4096;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct HookStdinPayload {
    pub(super) session_id: Option<String>,
    pub(super) cwd: Option<PathBuf>,
    pub(super) skip_turn: bool,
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

pub(super) fn parse_hook_input(agent: BoardAgent, bytes: &[u8]) -> Option<HookStdinPayload> {
    let trimmed = bytes.trim_ascii();
    if trimmed.is_empty() {
        return None;
    }
    parse_json_value(agent, trimmed).or_else(|| {
        let pos = trimmed.iter().position(|&b| b == b'\n')?;
        parse_json_value(agent, trimmed[..pos].trim_ascii())
    })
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
            Some(HookStdinPayload {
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
            Some(HookStdinPayload {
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
            Some(HookStdinPayload {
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
            Some(HookStdinPayload {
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
            Some(HookStdinPayload {
                session_id: Some("conv-1".to_owned()),
                cwd: Some(PathBuf::from("/tmp/work")),
                skip_turn: true,
            })
        );
        assert_eq!(
            parse_hook_input(BoardAgent::Claude, br#"{"session_id":"bad@host"}"#),
            Some(HookStdinPayload::default())
        );
        assert_eq!(
            parse_hook_input(BoardAgent::Claude, br#"{"session_id":"partial"#),
            None
        );
        assert_eq!(parse_hook_input(BoardAgent::Claude, b"   "), None);
    }
}
