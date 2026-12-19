use std::collections::BTreeSet;

use super::super::grammar::{
    BOARD_MAX_BODY_BYTES, BOARD_MAX_DEPS, BOARD_MAX_EVENT_BYTES, BOARD_MAX_REASON_BYTES,
    BOARD_MAX_REQUESTED_HANDLES, is_valid_board_channel,
};
use super::super::manifest::{BOARD_FORMAT, is_valid_board_handle};
use super::{ActorMeta, BoardEvent, BoardOp, EncodeError, MessageAwaitDelta, ThreadAwaitDelta};
use crate::id::EventId;
use crate::json::{self, Format, Object, Value};
use crate::time::MAX_MILLIS;

pub fn encode_board_event(event: &BoardEvent) -> Result<Vec<u8>, EncodeError> {
    if !is_uuid_v7(event.id) {
        return Err(EncodeError::NotUuidV7);
    }
    if event.id.millis() > MAX_MILLIS {
        return Err(EncodeError::TimestampOutOfRange);
    }
    let mut deps: Vec<EventId> = event.deps.clone();
    deps.sort_unstable();
    deps.dedup();
    if deps.len() > BOARD_MAX_DEPS {
        return Err(EncodeError::TooManyDeps {
            count: deps.len(),
            max: BOARD_MAX_DEPS,
        });
    }
    if deps.binary_search(&event.id).is_ok() {
        return Err(EncodeError::SelfDependency);
    }
    let actor_obj = encode_actor(&event.actor)?;
    let (op_name, target_val, data_obj) = encode_op(event.id, &event.op)?;

    let mut env = Object::new();
    env.insert("v".to_owned(), Value::from(BOARD_FORMAT));
    env.insert("id".to_owned(), Value::from(event.id));
    env.insert("replica".to_owned(), Value::from(event.replica));
    env.insert(
        "deps".to_owned(),
        Value::Array(deps.into_iter().map(Value::from).collect()),
    );
    env.insert("actor".to_owned(), Value::from(actor_obj));
    env.insert("op".to_owned(), Value::from(op_name));
    env.insert("target".to_owned(), target_val);
    env.insert("data".to_owned(), Value::from(data_obj));

    let mut encoded = json::write(&Value::from(env), Format::COMPACT)?;
    encoded.push('\n');
    let bytes = encoded.into_bytes();
    if bytes.len() > BOARD_MAX_EVENT_BYTES {
        return Err(EncodeError::LineTooLarge {
            len: bytes.len(),
            max: BOARD_MAX_EVENT_BYTES,
        });
    }
    Ok(bytes)
}

fn is_uuid_v7(id: EventId) -> bool {
    let raw = id.as_u128();
    let version = (raw >> 76) & 0xf;
    let variant = (raw >> 62) & 0x3;
    version == 7 && variant == 2
}

fn encode_actor(actor: &ActorMeta) -> Result<Object, EncodeError> {
    if !is_valid_board_handle(&actor.name) {
        return Err(EncodeError::InvalidHandle(actor.name.clone()));
    }
    let mut obj = Object::new();
    obj.insert("name".to_owned(), Value::from(actor.name.as_str()));
    for (key, value) in [
        ("agent", actor.agent.as_deref()),
        ("thread", actor.thread.as_deref()),
        ("project", actor.project.as_deref()),
    ] {
        if let Some(text) = value {
            if text.is_empty() {
                return Err(EncodeError::InvalidActor(key));
            }
            obj.insert(key.to_owned(), Value::from(text));
        }
    }
    Ok(obj)
}

pub fn validate_requested_handles(handles: &[String]) -> Result<Vec<String>, EncodeError> {
    validate_handles(handles, Some(BOARD_MAX_REQUESTED_HANDLES))
}

fn validate_handles(handles: &[String], max: Option<usize>) -> Result<Vec<String>, EncodeError> {
    let mut set = BTreeSet::new();
    for handle in handles {
        if !is_valid_board_handle(handle) {
            return Err(EncodeError::InvalidHandle(handle.clone()));
        }
        set.insert(handle.clone());
    }
    if let Some(limit) = max
        && set.len() > limit
    {
        return Err(EncodeError::TooManyHandles {
            count: set.len(),
            max: limit,
        });
    }
    Ok(set.into_iter().collect())
}

fn validate_body(body: &str) -> Result<(), EncodeError> {
    if body.is_empty() {
        return Err(EncodeError::EmptyBody);
    }
    if body.len() > BOARD_MAX_BODY_BYTES {
        return Err(EncodeError::BodyTooLarge {
            len: body.len(),
            max: BOARD_MAX_BODY_BYTES,
        });
    }
    Ok(())
}

fn validate_reason(reason: Option<&str>) -> Result<(), EncodeError> {
    if let Some(text) = reason
        && text.len() > BOARD_MAX_REASON_BYTES
    {
        return Err(EncodeError::ReasonTooLarge {
            len: text.len(),
            max: BOARD_MAX_REASON_BYTES,
        });
    }
    Ok(())
}

fn encode_op(
    event_id: EventId,
    op: &BoardOp,
) -> Result<(&'static str, Value, Object), EncodeError> {
    match op {
        BoardOp::ThreadOpen {
            channel,
            body,
            kind,
            awaiting,
        } => encode_thread_open(event_id, channel, body, kind, awaiting),
        BoardOp::MessageAdd {
            thread_uid,
            body,
            reply_to,
            await_delta,
        } => encode_message_add(event_id, *thread_uid, body, *reply_to, await_delta),
        BoardOp::ThreadStatus {
            thread_uid,
            status,
            reason,
        } => {
            if *thread_uid == event_id {
                return Err(EncodeError::SelfTarget);
            }
            validate_reason(reason.as_deref())?;
            let mut data = Object::new();
            data.insert("status".to_owned(), Value::from(status.as_str()));
            if let Some(reason) = reason {
                data.insert("reason".to_owned(), Value::from(reason.as_str()));
            }
            Ok(("thread_status", Value::from(*thread_uid), data))
        }
        BoardOp::ThreadAwait { thread_uid, delta } => {
            encode_thread_await(event_id, *thread_uid, delta)
        }
        BoardOp::MessageRetract {
            message_uid,
            state,
            reason,
        } => {
            if *message_uid == event_id {
                return Err(EncodeError::SelfTarget);
            }
            validate_reason(reason.as_deref())?;
            let mut data = Object::new();
            data.insert("retracted".to_owned(), Value::Bool(state.is_retracted()));
            if let Some(reason) = reason {
                data.insert("reason".to_owned(), Value::from(reason.as_str()));
            }
            Ok(("message_retract", Value::from(*message_uid), data))
        }
        BoardOp::Checkpoint => Ok(("checkpoint", Value::Null, Object::new())),
    }
}

fn encode_thread_open(
    event_id: EventId,
    channel: &str,
    body: &str,
    kind: &str,
    awaiting: &[String],
) -> Result<(&'static str, Value, Object), EncodeError> {
    if !is_valid_board_channel(channel) {
        return Err(EncodeError::InvalidChannel(channel.to_owned()));
    }
    validate_body(body)?;
    if kind.is_empty() {
        return Err(EncodeError::EmptyKind);
    }
    let awaiting = validate_requested_handles(awaiting)?;
    let mut data = Object::new();
    data.insert("channel".to_owned(), Value::from(channel));
    data.insert("body".to_owned(), Value::from(body));
    data.insert("kind".to_owned(), Value::from(kind));
    if !awaiting.is_empty() {
        data.insert("awaiting".to_owned(), Value::from(awaiting));
    }
    Ok(("thread_open", Value::from(event_id), data))
}

fn encode_message_add(
    event_id: EventId,
    thread_uid: EventId,
    body: &str,
    reply_to: Option<EventId>,
    await_delta: &MessageAwaitDelta,
) -> Result<(&'static str, Value, Object), EncodeError> {
    if thread_uid == event_id || reply_to == Some(event_id) {
        return Err(EncodeError::SelfTarget);
    }
    if await_delta.await_clear.is_clear() && await_delta.await_answer.is_some() {
        return Err(EncodeError::ConflictingAwaitMutation);
    }
    validate_body(body)?;
    let await_add = validate_requested_handles(&await_delta.await_add)?;
    let mut data = Object::new();
    data.insert("body".to_owned(), Value::from(body));
    if let Some(reply) = reply_to {
        data.insert("reply_to".to_owned(), Value::from(reply));
    }
    if let Some(answer) = await_delta.await_answer {
        let items: Vec<Value> = answer
            .as_wire_slice()
            .iter()
            .copied()
            .map(Value::from)
            .collect();
        data.insert("await_answer".to_owned(), Value::Array(items));
    }
    if !await_add.is_empty() {
        data.insert("await_add".to_owned(), Value::from(await_add));
    }
    if await_delta.await_clear.is_clear() {
        data.insert("await_clear".to_owned(), Value::Bool(true));
    }
    Ok(("message_add", Value::from(thread_uid), data))
}

fn encode_thread_await(
    event_id: EventId,
    thread_uid: EventId,
    delta: &ThreadAwaitDelta,
) -> Result<(&'static str, Value, Object), EncodeError> {
    if thread_uid == event_id {
        return Err(EncodeError::SelfTarget);
    }
    if delta.is_empty() {
        return Err(EncodeError::EmptyThreadAwait);
    }
    let mut data = Object::new();
    if let Some(replace) = &delta.await_replace {
        let keep = validate_handles(replace, None)?;
        data.insert("await_replace".to_owned(), Value::from(keep));
    }
    if !delta.await_add.is_empty() {
        let add = validate_requested_handles(&delta.await_add)?;
        data.insert("await_add".to_owned(), Value::from(add));
    }
    if delta.await_clear.is_clear() {
        data.insert("await_clear".to_owned(), Value::Bool(true));
    }
    if let Some(kind) = &delta.kind {
        if kind.is_empty() {
            return Err(EncodeError::EmptyKind);
        }
        data.insert("kind".to_owned(), Value::from(kind.as_str()));
    }
    Ok(("thread_await", Value::from(thread_uid), data))
}
