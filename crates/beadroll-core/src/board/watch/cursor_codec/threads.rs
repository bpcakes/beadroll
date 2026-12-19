use std::collections::BTreeMap;

use crate::board::cursor::fields::{decode_ids, encode_ids, parse_id, require_str};
use crate::board::parse::{AnswerError, parse_await_answer};
use crate::board::{Digest128, ThreadStatus};
use crate::id::EventId;
use crate::json::{Object, Value};

use super::{AwaitStateSnapshot, WatchCursorError, WatchedThreadState, invalid};

pub(super) fn encode_watched_thread(state: &WatchedThreadState) -> Value {
    let handoffs: Vec<Value> = match state.awaiting.caller_handoffs {
        Some(kind) => kind
            .as_wire_slice()
            .iter()
            .copied()
            .map(Value::from)
            .collect(),
        None => Vec::new(),
    };
    let mut obj = Object::new();
    obj.insert("status".to_owned(), Value::from(state.status.as_str()));
    obj.insert(
        "status_winner_id".to_owned(),
        state
            .status_winner_id
            .map_or(Value::Null, |id| Value::from(id.to_string())),
    );
    if !state.status_frontier.is_empty() {
        obj.insert(
            "status_frontier".to_owned(),
            encode_ids(&state.status_frontier),
        );
    }
    obj.insert("kind".to_owned(), Value::from(state.kind.as_str()));
    obj.insert(
        "kind_winner_id".to_owned(),
        state
            .kind_winner_id
            .map_or(Value::Null, |id| Value::from(id.to_string())),
    );
    if !state.kind_frontier.is_empty() {
        obj.insert("kind_frontier".to_owned(), encode_ids(&state.kind_frontier));
    }
    obj.insert(
        "root_retracted".to_owned(),
        Value::Bool(state.root_retracted),
    );
    obj.insert(
        "known_active_messages".to_owned(),
        encode_ids(&state.known_active_messages),
    );
    obj.insert(
        "retracted_messages".to_owned(),
        encode_ids(&state.retracted_messages),
    );
    if !state.message_retract_frontiers.is_empty() {
        obj.insert(
            "message_retract_frontiers".to_owned(),
            encode_id_vec_map(&state.message_retract_frontiers),
        );
    }
    if !state.delivered_escalate_ops.is_empty() {
        obj.insert(
            "delivered_escalate_ops".to_owned(),
            encode_ids(state.delivered_escalate_ops.keys()),
        );
        let mut digests = Object::new();
        for (id, digest) in &state.delivered_escalate_ops {
            if let Some(digest) = digest {
                digests.insert(id.to_string(), Value::from(digest.to_hex()));
            }
        }
        if !digests.is_empty() {
            obj.insert(
                "delivered_escalate_digests".to_owned(),
                Value::from(digests),
            );
        }
    }
    obj.insert(
        "actionable_handles".to_owned(),
        encode_str_slice(&state.awaiting.actionable_handles),
    );
    obj.insert(
        "caller_actionable".to_owned(),
        Value::Bool(state.awaiting.caller_actionable),
    );
    obj.insert("caller_handoffs".to_owned(), Value::Array(handoffs));
    obj.insert(
        "caller_tag_ids".to_owned(),
        encode_ids(&state.awaiting.caller_tag_ids),
    );
    obj.insert(
        "caller_requesters".to_owned(),
        encode_str_slice(&state.awaiting.caller_requesters),
    );
    obj.insert(
        "await_frontier".to_owned(),
        encode_ids(&state.awaiting.await_frontier),
    );
    Value::from(obj)
}

pub(super) fn decode_watched_threads(
    val: Option<&Value>,
) -> Result<BTreeMap<EventId, WatchedThreadState>, WatchCursorError> {
    let Some(Value::Object(map)) = val else {
        return Err(invalid("wait cursor `watched_threads` must be an object"));
    };
    let mut out = BTreeMap::new();
    for (raw_uid, entry) in map.iter() {
        let uid = parse_id(raw_uid, "watched_threads")?;
        let Value::Object(obj) = entry else {
            return Err(invalid(format!(
                "watched thread entry {raw_uid:?} must be an object"
            )));
        };
        let status_raw = require_str(obj, "status")?;
        let status = ThreadStatus::parse(status_raw)
            .ok_or_else(|| invalid(format!("invalid watched thread status {status_raw:?}")))?;
        let (status_winner_id, status_frontier) =
            decode_register(obj, "status_winner_id", "status_frontier")?;
        let kind = require_str(obj, "kind")?.to_owned();
        let (kind_winner_id, kind_frontier) =
            decode_register(obj, "kind_winner_id", "kind_frontier")?;
        let root_retracted = require_bool(obj, "root_retracted")?;
        let known_active_messages =
            decode_ids(obj.get("known_active_messages"), "known_active_messages")?;
        let retracted_messages = decode_ids(obj.get("retracted_messages"), "retracted_messages")?;
        let message_retract_frontiers = match obj.get("message_retract_frontiers") {
            None => BTreeMap::new(),
            Some(val) => decode_id_vec_map(val, "message_retract_frontiers")?,
        };
        let delivered_escalate_ops = decode_delivered_escalations(obj)?;
        let actionable_handles =
            decode_str_vec(obj.get("actionable_handles"), "actionable_handles")?;
        let caller_actionable = require_bool(obj, "caller_actionable")?;
        let caller_handoffs =
            parse_await_answer(obj.get("caller_handoffs").unwrap_or(&Value::Null))?;
        let caller_tag_ids = decode_id_vec(obj.get("caller_tag_ids"), "caller_tag_ids")?;
        let caller_requesters = decode_str_vec(obj.get("caller_requesters"), "caller_requesters")?;
        let await_frontier = match obj.get("await_frontier") {
            None => Vec::new(),
            Some(val) => decode_id_vec(Some(val), "await_frontier")?,
        };
        out.insert(
            uid,
            WatchedThreadState {
                status,
                status_winner_id,
                status_frontier,
                kind,
                kind_winner_id,
                kind_frontier,
                root_retracted,
                known_active_messages,
                retracted_messages,
                message_retract_frontiers,
                delivered_escalate_ops,
                awaiting: AwaitStateSnapshot {
                    actionable_handles,
                    caller_actionable,
                    caller_handoffs,
                    caller_tag_ids,
                    caller_requesters,
                    await_frontier,
                },
            },
        );
    }
    Ok(out)
}

fn decode_register(
    obj: &Object,
    winner_field: &'static str,
    frontier_field: &'static str,
) -> Result<(Option<EventId>, Vec<EventId>), WatchCursorError> {
    let winner = optional_id(obj.get(winner_field), winner_field)?;
    let mut frontier = match obj.get(frontier_field) {
        Some(ids) => decode_id_vec(Some(ids), frontier_field)?,
        None => Vec::new(),
    };
    if frontier.is_empty() {
        frontier.extend(winner);
    }
    Ok((winner, frontier))
}

fn decode_delivered_escalations(
    obj: &Object,
) -> Result<BTreeMap<EventId, Option<Digest128>>, WatchCursorError> {
    let mut delivered = BTreeMap::new();
    if let Some(ids) = obj.get("delivered_escalate_ops") {
        for id in decode_id_vec(Some(ids), "delivered_escalate_ops")? {
            delivered.insert(id, None);
        }
    }
    if let Some(value) = obj.get("delivered_escalate_digests") {
        let digests = value
            .as_object()
            .ok_or_else(|| invalid("wait cursor `delivered_escalate_digests` must be an object"))?;
        for (key, raw) in digests {
            let id = parse_id(key, "delivered_escalate_digests")?;
            let slot = delivered.get_mut(&id).ok_or_else(|| {
                invalid(format!(
                    "wait cursor has a digest for undelivered escalation {id}"
                ))
            })?;
            let digest = raw.as_str().and_then(Digest128::from_hex).ok_or_else(|| {
                invalid(format!(
                    "wait cursor has an invalid escalation digest for {id}"
                ))
            })?;
            *slot = Some(digest);
        }
    }
    Ok(delivered)
}

fn encode_id_vec_map(map: &BTreeMap<EventId, Vec<EventId>>) -> Value {
    let mut obj = Object::new();
    for (msg_uid, ops) in map {
        obj.insert(msg_uid.to_string(), encode_ids(ops));
    }
    Value::from(obj)
}

fn decode_id_vec_map(
    val: &Value,
    field: &'static str,
) -> Result<BTreeMap<EventId, Vec<EventId>>, WatchCursorError> {
    let Value::Object(obj) = val else {
        return Err(invalid(format!("wait cursor `{field}` must be an object")));
    };
    let mut out = BTreeMap::new();
    for (raw_msg, raw_ops) in obj.iter() {
        let msg_uid = parse_id(raw_msg, field)?;
        let ops = decode_id_vec(Some(raw_ops), field)?;
        out.insert(msg_uid, ops);
    }
    Ok(out)
}

fn encode_str_slice(items: &[String]) -> Value {
    Value::Array(items.iter().map(|s| Value::from(s.as_str())).collect())
}

fn require_bool(obj: &Object, field: &'static str) -> Result<bool, WatchCursorError> {
    obj.get(field)
        .and_then(Value::as_bool)
        .ok_or_else(|| invalid(format!("wait cursor missing bool `{field}`")))
}

fn optional_id(
    val: Option<&Value>,
    field: &'static str,
) -> Result<Option<EventId>, WatchCursorError> {
    match val {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Str(s)) => Ok(Some(parse_id(s, field)?)),
        Some(_) => Err(invalid(format!(
            "wait cursor `{field}` must be string or null"
        ))),
    }
}

fn decode_id_vec(
    val: Option<&Value>,
    field: &'static str,
) -> Result<Vec<EventId>, WatchCursorError> {
    let mut out: Vec<_> = decode_ids(val, field)?;
    out.sort_unstable();
    out.dedup();
    Ok(out)
}

fn decode_str_vec(
    val: Option<&Value>,
    field: &'static str,
) -> Result<Vec<String>, WatchCursorError> {
    let Some(Value::Array(items)) = val else {
        return Err(invalid(format!("wait cursor `{field}` must be an array")));
    };
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let Some(text) = item.as_str() else {
            return Err(invalid(format!(
                "wait cursor `{field}` must contain strings"
            )));
        };
        out.push(text.to_owned());
    }
    Ok(out)
}

impl From<AnswerError<'_>> for WatchCursorError {
    fn from(error: AnswerError<'_>) -> Self {
        match error {
            AnswerError::NotArray => invalid("wait cursor `caller_handoffs` must be an array"),
            AnswerError::NotString => invalid("wait cursor `caller_handoffs` must contain strings"),
            AnswerError::Unknown(name) => invalid(format!(
                "wait cursor has invalid caller_handoffs value {name:?}"
            )),
        }
    }
}
