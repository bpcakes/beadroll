use std::collections::BTreeSet;

use super::grammar::{
    BOARD_MAX_BODY_BYTES, BOARD_MAX_DEPS, BOARD_MAX_EVENT_BYTES, BOARD_MAX_REASON_BYTES,
    BOARD_MAX_REQUESTED_HANDLES, is_valid_board_channel,
};
use super::manifest::{BOARD_FORMAT, is_valid_board_handle};
use crate::id::{EventId, ReplicaId};
use crate::json::{self, Format, Object, Value, WriteError};
use crate::time::MAX_MILLIS;

pub const DEFAULT_THREAD_KIND: &str = "fyi";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActorMeta {
    pub name: String,
    pub agent: Option<String>,
    pub thread: Option<String>,
    pub project: Option<String>,
}

impl ActorMeta {
    pub fn named(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            agent: None,
            thread: None,
            project: None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ThreadStatus {
    Open,
    Resolved,
    Archived,
}

impl ThreadStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Resolved => "resolved",
            Self::Archived => "archived",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "open" => Some(Self::Open),
            "resolved" => Some(Self::Resolved),
            "archived" => Some(Self::Archived),
            _ => None,
        }
    }

    pub const fn clears_awaiting(self) -> bool {
        matches!(self, Self::Resolved | Self::Archived)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AwaitAnswerKind {
    Explicit,
    Auto,
    Both,
}

impl AwaitAnswerKind {
    pub const fn includes_explicit(self) -> bool {
        matches!(self, Self::Explicit | Self::Both)
    }

    pub const fn includes_auto(self) -> bool {
        matches!(self, Self::Auto | Self::Both)
    }

    pub const fn as_wire_slice(self) -> &'static [&'static str] {
        match self {
            Self::Explicit => &["explicit"],
            Self::Auto => &["auto"],
            Self::Both => &["explicit", "auto"],
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ClearAwaiting {
    #[default]
    Keep,
    Clear,
}

impl ClearAwaiting {
    pub const fn is_clear(self) -> bool {
        matches!(self, Self::Clear)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RetractState {
    Active,
    Retracted,
}

impl RetractState {
    pub const fn is_retracted(self) -> bool {
        matches!(self, Self::Retracted)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MessageAwaitDelta {
    pub await_answer: Option<AwaitAnswerKind>,
    pub await_add: Vec<String>,
    pub await_clear: ClearAwaiting,
}

impl MessageAwaitDelta {
    pub fn is_empty(&self) -> bool {
        self.await_answer.is_none() && self.await_add.is_empty() && !self.await_clear.is_clear()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ThreadAwaitDelta {
    pub await_replace: Option<Vec<String>>,
    pub await_add: Vec<String>,
    pub await_clear: ClearAwaiting,
    pub kind: Option<String>,
}

impl ThreadAwaitDelta {
    pub fn has_await_mutation(&self) -> bool {
        self.await_replace.is_some() || !self.await_add.is_empty() || self.await_clear.is_clear()
    }

    pub fn is_empty(&self) -> bool {
        !self.has_await_mutation() && self.kind.is_none()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BoardOp {
    ThreadOpen {
        channel: String,
        body: String,
        kind: String,
        awaiting: Vec<String>,
    },
    MessageAdd {
        thread_uid: EventId,
        body: String,
        reply_to: Option<EventId>,
        await_delta: MessageAwaitDelta,
    },
    ThreadStatus {
        thread_uid: EventId,
        status: ThreadStatus,
        reason: Option<String>,
    },
    ThreadAwait {
        thread_uid: EventId,
        delta: ThreadAwaitDelta,
    },
    MessageRetract {
        message_uid: EventId,
        state: RetractState,
        reason: Option<String>,
    },
    Checkpoint,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BoardEvent {
    pub id: EventId,
    pub replica: ReplicaId,
    pub deps: Vec<EventId>,
    pub actor: ActorMeta,
    pub op: BoardOp,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum TroubleKind {
    Invalid,
    Quarantined,
    Flaw,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BoardDiagnostic {
    pub kind: TroubleKind,
    pub event: Option<EventId>,
    pub target: Option<EventId>,
    pub origin: Option<String>,
    pub problem: String,
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum EncodeError {
    #[error("event timestamp exceeds MAX_MILLIS")]
    TimestampOutOfRange,
    #[error("event has {count} deps, maximum is {max}")]
    TooManyDeps { count: usize, max: usize },
    #[error("event cannot depend on itself")]
    SelfDependency,
    #[error("event target cannot equal event id for this op")]
    SelfTarget,
    #[error("invalid board handle {0:?}")]
    InvalidHandle(String),
    #[error("invalid board actor metadata: {0}")]
    InvalidActor(&'static str),
    #[error("invalid board channel {0:?}")]
    InvalidChannel(String),
    #[error("message body must be non-empty")]
    EmptyBody,
    #[error("message body is {len} bytes, maximum is {max}")]
    BodyTooLarge { len: usize, max: usize },
    #[error("reason is {len} bytes, maximum is {max}")]
    ReasonTooLarge { len: usize, max: usize },
    #[error("thread kind must be non-empty")]
    EmptyKind,
    #[error("requested {count} handles, maximum is {max}")]
    TooManyHandles { count: usize, max: usize },
    #[error("thread_await must specify at least one await or kind mutation")]
    EmptyThreadAwait,
    #[error("encoded board event line is {len} bytes, maximum is {max}")]
    LineTooLarge { len: usize, max: usize },
    #[error("json encoding error: {0}")]
    Json(#[from] WriteError),
}

pub fn encode_board_event(event: &BoardEvent) -> Result<Vec<u8>, EncodeError> {
    if event.id.millis() > MAX_MILLIS {
        return Err(EncodeError::TimestampOutOfRange);
    }
    if event.deps.len() > BOARD_MAX_DEPS {
        return Err(EncodeError::TooManyDeps {
            count: event.deps.len(),
            max: BOARD_MAX_DEPS,
        });
    }
    let mut deps: Vec<EventId> = event.deps.clone();
    deps.sort_unstable();
    deps.dedup();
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
    let awaiting = validate_handles(awaiting, Some(BOARD_MAX_REQUESTED_HANDLES))?;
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
    validate_body(body)?;
    let await_add = validate_handles(&await_delta.await_add, Some(BOARD_MAX_REQUESTED_HANDLES))?;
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
        let add = validate_handles(&delta.await_add, Some(BOARD_MAX_REQUESTED_HANDLES))?;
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
