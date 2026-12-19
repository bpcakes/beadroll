mod version;

use std::collections::BTreeSet;

use super::event::{
    ActorMeta, AwaitAnswerKind, BoardOp, ClearAwaiting, DEFAULT_THREAD_KIND, MessageAwaitDelta,
    RetractState, ThreadAwaitDelta, ThreadStatus,
};
use super::grammar::{BOARD_MAX_DEPS, BOARD_MAX_EVENT_BYTES, is_valid_board_channel};
use super::manifest::is_valid_board_handle;
use crate::id::{EventId, ReplicaId};
use crate::json::{self, Object, Value};
use crate::text::strip_bytes;
use crate::time::MAX_MILLIS;
use version::{EnvelopeVersion, parse_envelope_version};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ParsedPayload {
    Op {
        actor: ActorMeta,
        op: BoardOp,
        degraded_await: Option<String>,
    },
    Flaw {
        target: Option<EventId>,
        reason: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ParsedHomeRecord {
    pub(crate) id: EventId,
    pub(crate) replica: ReplicaId,
    pub(crate) deps: Box<[EventId]>,
    pub(crate) raw: Vec<u8>,
    pub(crate) payload: ParsedPayload,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ParsedLine {
    Blank,
    Invalid {
        event: Option<EventId>,
        problem: String,
    },
    Home(Box<ParsedHomeRecord>),
}

pub(crate) fn parse_board_line(raw_line: &[u8], segment_replica: ReplicaId) -> ParsedLine {
    parse_board_line_with_id(raw_line, segment_replica).0
}

pub(super) fn parse_board_line_with_id(
    raw_line: &[u8],
    segment_replica: ReplicaId,
) -> (ParsedLine, Option<EventId>) {
    if raw_line.len().saturating_add(1) > BOARD_MAX_EVENT_BYTES {
        return (
            ParsedLine::Invalid {
                event: None,
                problem: format!(
                    "board event line exceeds maximum of {BOARD_MAX_EVENT_BYTES} bytes including LF"
                ),
            },
            None,
        );
    }
    if strip_bytes(raw_line).is_empty() {
        return (ParsedLine::Blank, None);
    }
    if std::str::from_utf8(raw_line).is_err() {
        return (invalid(None, "board event line is not valid UTF-8"), None);
    }
    let Ok(parsed) = json::parse_strict(raw_line) else {
        return (
            invalid(None, "board event line is not valid strict JSON"),
            None,
        );
    };
    let Value::Object(obj) = parsed.value else {
        return (invalid(None, "board event line is not a JSON object"), None);
    };
    // Rekey needs the claimed ID even when a missing version leaves the diagnostic anonymous.
    let id = parse_uuid(obj.get("id"));
    (parse_envelope(raw_line, segment_replica, &obj, id), id)
}

fn parse_envelope(
    raw_line: &[u8],
    segment_replica: ReplicaId,
    obj: &Object,
    id: Option<EventId>,
) -> ParsedLine {
    let Some(version) = parse_envelope_version(obj.get("v"), raw_line) else {
        return invalid(None, "board event is missing integer version v");
    };
    let Some(id) = id else {
        return invalid(None, "board event has missing or invalid id");
    };
    if id.millis() > MAX_MILLIS {
        return invalid(Some(id), "board event id timestamp exceeds MAX_MILLIS");
    }
    let Some(replica) = obj
        .get("replica")
        .and_then(Value::as_str)
        .and_then(ReplicaId::parse)
    else {
        return invalid(Some(id), "board event has missing or invalid replica");
    };
    if replica != segment_replica {
        return ParsedLine::Invalid {
            event: Some(id),
            problem: format!(
                "board event replica {replica} does not match segment replica {segment_replica}"
            ),
        };
    }
    let deps = match parse_deps(obj.get("deps"), id) {
        Ok(deps) => deps,
        Err(problem) => {
            return ParsedLine::Invalid {
                event: Some(id),
                problem,
            };
        }
    };

    let raw_target = parse_uuid(obj.get("target"));
    let payload = match version {
        EnvelopeVersion::Other(label) => ParsedPayload::Flaw {
            target: raw_target,
            reason: format!("unsupported board event version {label}"),
        },
        EnvelopeVersion::V2 => match parse_v2_payload(id, obj) {
            Ok((actor, op, degraded_await)) => ParsedPayload::Op {
                actor,
                op,
                degraded_await,
            },
            Err(reason) => ParsedPayload::Flaw {
                target: raw_target,
                reason,
            },
        },
    };

    ParsedLine::Home(Box::new(ParsedHomeRecord {
        id,
        replica,
        deps,
        raw: raw_line.to_vec(),
        payload,
    }))
}

fn invalid(event: Option<EventId>, msg: &str) -> ParsedLine {
    ParsedLine::Invalid {
        event,
        problem: msg.to_owned(),
    }
}

fn parse_uuid(value: Option<&Value>) -> Option<EventId> {
    value.and_then(Value::as_str).and_then(EventId::parse)
}

fn parse_deps(value: Option<&Value>, self_id: EventId) -> Result<Box<[EventId]>, String> {
    let items = value
        .and_then(Value::as_array)
        .ok_or_else(|| "board event deps must be an array".to_owned())?;
    if items.len() > BOARD_MAX_DEPS {
        return Err(format!(
            "board event deps has {} entries, maximum is {BOARD_MAX_DEPS}",
            items.len()
        ));
    }
    let mut deps = Vec::with_capacity(items.len());
    for item in items {
        let dep = item
            .as_str()
            .and_then(EventId::parse)
            .ok_or_else(|| "board event deps contains invalid event id".to_owned())?;
        if dep == self_id {
            return Err("board event depends on itself".to_owned());
        }
        deps.push(dep);
    }
    deps.sort_unstable();
    deps.dedup();
    Ok(deps.into_boxed_slice())
}

fn parse_v2_payload(
    id: EventId,
    obj: &Object,
) -> Result<(ActorMeta, BoardOp, Option<String>), String> {
    let actor = parse_actor(obj.get("actor"))?;
    let op_name = obj
        .get("op")
        .and_then(Value::as_str)
        .ok_or_else(|| "board event has missing or non-string op".to_owned())?;
    let data = obj
        .get("data")
        .and_then(Value::as_object)
        .ok_or_else(|| "board event has missing or non-object data".to_owned())?;
    let target = obj.get("target");
    let (op, degraded) = match op_name {
        "thread_open" => (parse_thread_open(id, target, data)?, None),
        "message_add" => parse_message_add(target, data)?,
        "thread_status" => (parse_thread_status(target, data)?, None),
        "thread_await" => (parse_thread_await(target, data)?, None),
        "message_retract" => (parse_message_retract(target, data)?, None),
        "checkpoint" => (parse_checkpoint(target)?, None),
        other => return Err(format!("unknown board op {other:?}")),
    };
    Ok((actor, op, degraded))
}

fn parse_actor(value: Option<&Value>) -> Result<ActorMeta, String> {
    let obj = value
        .and_then(Value::as_object)
        .ok_or_else(|| "board event actor must be an object".to_owned())?;
    let name = obj
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| "board event actor.name must be a string".to_owned())?;
    if !is_valid_board_handle(name) {
        return Err(format!("invalid board actor handle {name:?}"));
    }
    Ok(ActorMeta {
        name: name.to_owned(),
        agent: parse_optional_nonempty_str(obj.get("agent"), "actor.agent")?,
        thread: parse_optional_nonempty_str(obj.get("thread"), "actor.thread")?,
        project: parse_optional_nonempty_str(obj.get("project"), "actor.project")?,
    })
}

fn parse_optional_nonempty_str(
    value: Option<&Value>,
    field: &str,
) -> Result<Option<String>, String> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Str(text)) if !text.is_empty() => Ok(Some(text.clone())),
        Some(Value::Str(_)) => Ok(None),
        Some(_) => Err(format!("board event {field} must be a string")),
    }
}

fn parse_optional_reason(value: Option<&Value>) -> Result<Option<String>, String> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Str(text)) => Ok(Some(text.clone())),
        Some(_) => Err("board event reason must be a string".to_owned()),
    }
}

fn parse_handle_array(value: &Value, field: &str) -> Result<Vec<String>, String> {
    let items = value
        .as_array()
        .ok_or_else(|| format!("board event {field} must be an array"))?;
    let mut handles = BTreeSet::new();
    for item in items {
        let handle = item
            .as_str()
            .ok_or_else(|| format!("board event {field} entries must be strings"))?;
        if !is_valid_board_handle(handle) {
            return Err(format!("board event {field} has invalid handle {handle:?}"));
        }
        handles.insert(handle.to_owned());
    }
    Ok(handles.into_iter().collect())
}

fn parse_thread_open(
    id: EventId,
    target: Option<&Value>,
    data: &Object,
) -> Result<BoardOp, String> {
    if parse_uuid(target) != Some(id) {
        return Err("thread_open target must equal event id".to_owned());
    }
    let channel = data
        .get("channel")
        .and_then(Value::as_str)
        .ok_or_else(|| "thread_open requires string channel".to_owned())?;
    if !is_valid_board_channel(channel) {
        return Err(format!("thread_open has invalid channel {channel:?}"));
    }
    let body = data
        .get("body")
        .and_then(Value::as_str)
        .filter(|b| !b.is_empty())
        .ok_or_else(|| "thread_open requires non-empty string body".to_owned())?;
    let kind = match data.get("kind") {
        None | Some(Value::Null) => DEFAULT_THREAD_KIND.to_owned(),
        Some(Value::Str(text)) if !text.is_empty() => text.clone(),
        Some(_) => return Err("thread_open kind must be a non-empty string".to_owned()),
    };
    let awaiting = match data.get("awaiting") {
        None | Some(Value::Null) => Vec::new(),
        Some(value) => parse_handle_array(value, "awaiting")?,
    };
    Ok(BoardOp::ThreadOpen {
        channel: channel.to_owned(),
        body: body.to_owned(),
        kind,
        awaiting,
    })
}

fn parse_message_add(
    target: Option<&Value>,
    data: &Object,
) -> Result<(BoardOp, Option<String>), String> {
    let thread_uid =
        parse_uuid(target).ok_or_else(|| "message_add requires UUID target".to_owned())?;
    let body = data
        .get("body")
        .and_then(Value::as_str)
        .filter(|b| !b.is_empty())
        .ok_or_else(|| "message_add requires non-empty string body".to_owned())?;
    let reply_to = match data.get("reply_to") {
        None | Some(Value::Null) => None,
        Some(value) => Some(
            parse_uuid(Some(value))
                .ok_or_else(|| "message_add reply_to must be a UUID".to_owned())?,
        ),
    };
    let (await_delta, degraded) = match parse_message_await_delta(data) {
        Ok(delta) => (delta, None),
        Err(reason) => (MessageAwaitDelta::default(), Some(reason)),
    };
    Ok((
        BoardOp::MessageAdd {
            thread_uid,
            body: body.to_owned(),
            reply_to,
            await_delta,
        },
        degraded,
    ))
}

fn parse_message_await_delta(data: &Object) -> Result<MessageAwaitDelta, String> {
    for key in data.keys() {
        if key.starts_with("await_")
            && !matches!(key.as_str(), "await_answer" | "await_add" | "await_clear")
        {
            return Err(format!("unknown message_add await subfield {key:?}"));
        }
    }
    let await_answer = match data.get("await_answer") {
        None => None,
        Some(value) => parse_await_answer(value).map_err(|error| {
            match error {
                AnswerError::NotArray => "await_answer must be an array",
                AnswerError::NotString | AnswerError::Unknown(_) => {
                    r#"await_answer entries must be "explicit" or "auto""#
                }
            }
            .to_owned()
        })?,
    };
    let await_add = match data.get("await_add") {
        None => Vec::new(),
        Some(value) => parse_handle_array(value, "await_add")?,
    };
    let await_clear = match data.get("await_clear") {
        None => ClearAwaiting::Keep,
        Some(Value::Bool(true)) => ClearAwaiting::Clear,
        Some(_) => return Err("await_clear must be boolean true".to_owned()),
    };
    Ok(MessageAwaitDelta {
        await_answer,
        await_add,
        await_clear,
    })
}

pub(super) enum AnswerError<'a> {
    NotArray,
    NotString,
    Unknown(&'a str),
}

pub(super) fn parse_await_answer(
    value: &Value,
) -> Result<Option<AwaitAnswerKind>, AnswerError<'_>> {
    let items = value.as_array().ok_or(AnswerError::NotArray)?;
    let (mut explicit, mut auto) = (false, false);
    let mut unknown = None;
    for item in items {
        match item.as_str().ok_or(AnswerError::NotString)? {
            "explicit" => explicit = true,
            "auto" => auto = true,
            name => {
                unknown.get_or_insert(name);
            }
        }
    }
    // Private cursors validate the string types before reporting an unknown name.
    if let Some(name) = unknown {
        return Err(AnswerError::Unknown(name));
    }
    Ok(match (explicit, auto) {
        (false, false) => None,
        (true, false) => Some(AwaitAnswerKind::Explicit),
        (false, true) => Some(AwaitAnswerKind::Auto),
        (true, true) => Some(AwaitAnswerKind::Both),
    })
}

fn parse_thread_status(target: Option<&Value>, data: &Object) -> Result<BoardOp, String> {
    let thread_uid =
        parse_uuid(target).ok_or_else(|| "thread_status requires UUID target".to_owned())?;
    let status = data
        .get("status")
        .and_then(Value::as_str)
        .and_then(ThreadStatus::parse)
        .ok_or_else(|| "thread_status requires status open, resolved, or archived".to_owned())?;
    Ok(BoardOp::ThreadStatus {
        thread_uid,
        status,
        reason: parse_optional_reason(data.get("reason"))?,
    })
}

fn parse_thread_await(target: Option<&Value>, data: &Object) -> Result<BoardOp, String> {
    let thread_uid =
        parse_uuid(target).ok_or_else(|| "thread_await requires UUID target".to_owned())?;
    for key in data.keys() {
        if key.starts_with("await_")
            && !matches!(key.as_str(), "await_replace" | "await_add" | "await_clear")
        {
            return Err(format!("unsupported thread_await subfield {key:?}"));
        }
    }
    let await_replace = match data.get("await_replace") {
        None => None,
        Some(value) => Some(parse_handle_array(value, "await_replace")?),
    };
    let await_add = match data.get("await_add") {
        None => Vec::new(),
        Some(value) => parse_handle_array(value, "await_add")?,
    };
    let await_clear = match data.get("await_clear") {
        None => ClearAwaiting::Keep,
        Some(Value::Bool(true)) => ClearAwaiting::Clear,
        Some(_) => return Err("thread_await await_clear must be boolean true".to_owned()),
    };
    let kind = match data.get("kind") {
        None | Some(Value::Null) => None,
        Some(Value::Str(text)) if !text.is_empty() => Some(text.clone()),
        Some(_) => return Err("thread_await kind must be a non-empty string".to_owned()),
    };
    let delta = ThreadAwaitDelta {
        await_replace,
        await_add,
        await_clear,
        kind,
    };
    if delta.is_empty() {
        return Err("thread_await must specify at least one await or kind mutation".to_owned());
    }
    Ok(BoardOp::ThreadAwait { thread_uid, delta })
}

fn parse_message_retract(target: Option<&Value>, data: &Object) -> Result<BoardOp, String> {
    let message_uid =
        parse_uuid(target).ok_or_else(|| "message_retract requires UUID target".to_owned())?;
    let state = match data.get("retracted") {
        Some(Value::Bool(true)) => RetractState::Retracted,
        Some(Value::Bool(false)) => RetractState::Active,
        _ => return Err("message_retract requires boolean retracted".to_owned()),
    };
    Ok(BoardOp::MessageRetract {
        message_uid,
        state,
        reason: parse_optional_reason(data.get("reason"))?,
    })
}

fn parse_checkpoint(target: Option<&Value>) -> Result<BoardOp, String> {
    if !matches!(target, Some(Value::Null)) {
        return Err("checkpoint target must be null".to_owned());
    }
    Ok(BoardOp::Checkpoint)
}
