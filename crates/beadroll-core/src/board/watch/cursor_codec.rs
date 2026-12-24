#[cfg(test)]
mod tests;
mod threads;

use std::collections::{BTreeMap, BTreeSet};

use crate::board::cursor::fields::{FieldError, parse_id, require_str, require_u64};
use crate::board::cursor::write_bounded_cursor;
use crate::board::{
    AwaitAnswerKind, BoardCursor, Digest128, InboxScope, ThreadStatus, is_valid_board_channel,
};
use crate::id::EventId;
use crate::json::{self, Fields, Int, Object, Value};

use threads::{decode_watched_threads, encode_watched_thread};

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum WatchCursorError {
    #[error("{0}")]
    Invalid(String),
    #[error("board entry caller {actual:?} does not match {expected:?}")]
    CallerMismatch { actual: String, expected: String },
    #[error(transparent)]
    Write(#[from] json::WriteError),
}

fn invalid(message: impl Into<String>) -> WatchCursorError {
    WatchCursorError::Invalid(message.into())
}

pub const WAIT_CURSOR_VERSION: u64 = 1;
pub const MAX_WAIT_CURSOR_BYTES: usize = 16 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct BoardKey {
    pub store_id: String,
    pub generation: String,
}

impl BoardKey {
    fn as_map_key(&self) -> String {
        format!("{}:{}", self.store_id, self.generation)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WaitFilter {
    All,
    Inbox,
    InboxMine,
    Channel(String),
    Thread {
        store_id: String,
        generation: String,
        thread_uid: EventId,
    },
}

impl WaitFilter {
    pub const fn is_inbox(&self) -> bool {
        matches!(self, Self::Inbox | Self::InboxMine)
    }

    pub const fn inbox_scope(&self) -> Option<InboxScope> {
        match self {
            Self::Inbox => Some(InboxScope::All),
            Self::InboxMine => Some(InboxScope::Mine),
            Self::All | Self::Channel(_) | Self::Thread { .. } => None,
        }
    }

    pub fn mode_name(&self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Inbox | Self::InboxMine => "inbox",
            Self::Channel(_) => "channel",
            Self::Thread { .. } => "thread",
        }
    }
    pub fn describe(&self) -> String {
        match self {
            Self::All => "all".to_owned(),
            Self::Inbox => "inbox".to_owned(),
            Self::InboxMine => "inbox:mine".to_owned(),
            Self::Channel(ch) => format!("channel:{ch}"),
            Self::Thread {
                store_id,
                thread_uid,
                ..
            } => format!("thread:{store_id}:{thread_uid}"),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AwaitStateSnapshot {
    pub(super) actionable_handles: Vec<String>,
    pub(super) caller_actionable: bool,
    pub(super) caller_handoffs: Option<AwaitAnswerKind>,
    pub(super) caller_tag_ids: Vec<EventId>,
    pub(super) caller_requesters: Vec<String>,
    pub(super) await_frontier: Vec<EventId>,
}

impl AwaitStateSnapshot {
    pub(super) fn same_state(&self, other: &Self) -> bool {
        self.actionable_handles == other.actionable_handles
            && self.caller_actionable == other.caller_actionable
            && self.caller_handoffs == other.caller_handoffs
            && self.caller_tag_ids == other.caller_tag_ids
            && self.caller_requesters == other.caller_requesters
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WatchedThreadState {
    pub(super) status: ThreadStatus,
    pub(super) status_winner_id: Option<EventId>,
    pub(super) status_frontier: Vec<EventId>,
    pub(super) kind: String,
    pub(super) kind_winner_id: Option<EventId>,
    pub(super) kind_frontier: Vec<EventId>,
    pub(super) root_retracted: bool,
    pub(super) known_active_messages: BTreeSet<EventId>,
    pub(super) retracted_messages: BTreeSet<EventId>,
    pub(super) message_retract_frontiers: BTreeMap<EventId, Vec<EventId>>,
    pub(super) delivered_escalate_ops: BTreeMap<EventId, Option<Digest128>>,
    pub(super) awaiting: AwaitStateSnapshot,
}

impl WatchedThreadState {
    pub(super) fn delivered_escalation(&self, id: EventId, digest: Digest128) -> bool {
        // Older private cursors only recorded the event ID.
        self.delivered_escalate_ops
            .get(&id)
            .is_some_and(|prior| prior.is_none_or(|d| d == digest))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BoardWatchState {
    pub key: BoardKey,
    pub caller_key: String,
    pub cursor: BoardCursor,
    pub watched_threads: BTreeMap<EventId, WatchedThreadState>,
}

impl BoardWatchState {
    pub fn validate_caller(&self, expected: &str) -> Result<(), WatchCursorError> {
        if self.caller_key != expected {
            return Err(WatchCursorError::CallerMismatch {
                actual: self.caller_key.clone(),
                expected: expected.to_owned(),
            });
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WaitCursorFile {
    pub version: u64,
    pub caller_binding: String,
    pub filter: WaitFilter,
    pub boards: BTreeMap<BoardKey, BoardWatchState>,
}

/// Return the state actually saved, including any compaction of optional dependency hints.
pub fn encode_wait_cursor_file(
    file: WaitCursorFile,
) -> Result<(WaitCursorFile, Vec<u8>), WatchCursorError> {
    encode_wait_cursor_bounded(file, MAX_WAIT_CURSOR_BYTES)
}

fn encode_wait_cursor_bounded(
    mut file: WaitCursorFile,
    max_bytes: usize,
) -> Result<(WaitCursorFile, Vec<u8>), WatchCursorError> {
    let mut boards_obj = Object::new();
    for (key, entry) in &file.boards {
        boards_obj.insert(key.as_map_key(), encode_board_entry(entry)?);
    }
    let root = Fields::new()
        .with("version", Int::from_u64(WAIT_CURSOR_VERSION))
        .with("caller", file.caller_binding.as_str())
        .with("filter", encode_filter(&file.filter))
        .with("boards", boards_obj);
    let bytes = write_bounded_cursor(Value::from(root), max_bytes, |value| {
        if !shed_board_dependencies(value) {
            return false;
        }
        for state in file.boards.values_mut() {
            state.cursor.clear_dependency_hints();
        }
        true
    })?
    .ok_or_else(|| {
        invalid(format!(
            "wait cursor file exceeds maximum size of {max_bytes} bytes"
        ))
    })?;
    Ok((file, bytes))
}

fn shed_board_dependencies(value: &mut Value) -> bool {
    let mut changed = false;
    if let Value::Object(root) = value
        && let Some(Value::Object(boards)) = root.get_mut("boards")
    {
        for board in boards.values_mut() {
            if let Value::Object(entry) = board
                && let Some(cursor) = entry.get_mut("cursor")
            {
                changed |= BoardCursor::shed_encoded_dependencies(cursor);
            }
        }
    }
    changed
}

pub fn decode_wait_cursor_file(bytes: &[u8]) -> Result<WaitCursorFile, WatchCursorError> {
    if std::str::from_utf8(bytes).is_err() {
        return Err(invalid("wait cursor file is not valid UTF-8"));
    }
    let parsed = json::parse_strict(bytes)
        .map_err(|err| invalid(format!("wait cursor JSON parse error: {err}")))?;
    let Value::Object(obj) = parsed.value else {
        return Err(invalid("wait cursor file root must be a JSON object"));
    };
    let version = require_u64(&obj, "version")?;
    if version != WAIT_CURSOR_VERSION {
        return Err(invalid(format!(
            "unsupported wait cursor file version {version}"
        )));
    }
    let caller_binding = require_str(&obj, "caller")?.to_owned();
    if caller_binding.is_empty() {
        return Err(invalid("wait cursor file `caller` must not be empty"));
    }
    let filter = decode_filter(obj.get("filter"))?;
    let boards = decode_boards(obj.get("boards"))?;
    Ok(WaitCursorFile {
        version,
        caller_binding,
        filter,
        boards,
    })
}

fn encode_filter(filter: &WaitFilter) -> Value {
    let fields = Fields::new().with("mode", filter.mode_name());
    match filter {
        WaitFilter::All | WaitFilter::Inbox => fields,
        WaitFilter::InboxMine => fields.with("scope", "mine"),
        WaitFilter::Channel(ch) => fields.with("channel", ch.as_str()),
        WaitFilter::Thread {
            store_id,
            generation,
            thread_uid,
        } => fields
            .with("store_id", store_id.as_str())
            .with("generation", generation.as_str())
            .with("thread_uid", *thread_uid),
    }
    .into_value()
}

fn decode_filter(val: Option<&Value>) -> Result<WaitFilter, WatchCursorError> {
    let Some(Value::Object(obj)) = val else {
        return Err(invalid("wait cursor file `filter` must be an object"));
    };
    match require_str(obj, "mode")? {
        "all" => Ok(WaitFilter::All),
        "inbox" => match obj.get("scope") {
            None | Some(Value::Null) => Ok(WaitFilter::Inbox),
            Some(Value::Str(s)) if s == "all" => Ok(WaitFilter::Inbox),
            Some(Value::Str(s)) if s == "mine" => Ok(WaitFilter::InboxMine),
            Some(_) => Err(invalid("wait cursor file has invalid inbox `scope`")),
        },
        "channel" => {
            let ch = require_str(obj, "channel")?.to_owned();
            if !is_valid_board_channel(&ch) {
                return Err(invalid(format!(
                    "wait cursor file has invalid channel {ch:?}"
                )));
            }
            Ok(WaitFilter::Channel(ch))
        }
        "thread" => {
            let store_id = require_str(obj, "store_id")?.to_owned();
            let generation = require_str(obj, "generation")?.to_owned();
            let thread_uid = parse_id(require_str(obj, "thread_uid")?, "filter.thread_uid")?;
            Ok(WaitFilter::Thread {
                store_id,
                generation,
                thread_uid,
            })
        }
        other => Err(invalid(format!(
            "wait cursor file has unknown filter mode {other:?}"
        ))),
    }
}

fn encode_board_entry(entry: &BoardWatchState) -> Result<Value, WatchCursorError> {
    let cursor_val = entry
        .cursor
        .to_value()
        .map_err(|err| invalid(format!("invalid board cursor in wait cursor file: {err}")))?;
    let mut threads_obj = Object::new();
    for (&uid, state) in &entry.watched_threads {
        threads_obj.insert(uid.to_string(), encode_watched_thread(state));
    }
    Ok(Fields::new()
        .with("store_id", entry.key.store_id.as_str())
        .with("generation", entry.key.generation.as_str())
        .with("caller", entry.caller_key.as_str())
        .with("cursor", cursor_val)
        .with("watched_threads", threads_obj)
        .into_value())
}

fn decode_boards(
    val: Option<&Value>,
) -> Result<BTreeMap<BoardKey, BoardWatchState>, WatchCursorError> {
    let Some(Value::Object(map)) = val else {
        return Err(invalid("wait cursor file `boards` must be an object"));
    };
    let mut boards = BTreeMap::new();
    for (raw_key, entry_val) in map.iter() {
        let Value::Object(obj) = entry_val else {
            return Err(invalid(format!(
                "wait cursor board entry {raw_key:?} must be an object"
            )));
        };
        let store_id = require_str(obj, "store_id")?.to_owned();
        let generation = require_str(obj, "generation")?.to_owned();
        let key = BoardKey {
            store_id,
            generation,
        };
        if key.as_map_key() != *raw_key {
            return Err(invalid(format!(
                "wait cursor board key {raw_key:?} does not match store_id/generation"
            )));
        }
        let caller_key = require_str(obj, "caller")?.to_owned();
        let Some(Value::Object(cursor_obj)) = obj.get("cursor") else {
            return Err(invalid(format!(
                "wait cursor board entry {raw_key:?} missing `cursor` object"
            )));
        };
        let cursor = BoardCursor::decode_object(cursor_obj).map_err(|err| {
            invalid(format!(
                "wait cursor board entry {raw_key:?} has invalid cursor: {err}"
            ))
        })?;
        if cursor.caller != caller_key {
            return Err(invalid(format!(
                "wait cursor board entry {raw_key:?} caller mismatch"
            )));
        }
        let watched_threads = decode_watched_threads(obj.get("watched_threads"))?;
        boards.insert(
            key.clone(),
            BoardWatchState {
                key,
                caller_key,
                cursor,
                watched_threads,
            },
        );
    }
    Ok(boards)
}

impl From<FieldError> for WatchCursorError {
    fn from(error: FieldError) -> Self {
        invalid(match error {
            FieldError::MissingString(field) => format!("wait cursor missing string `{field}`"),
            FieldError::MissingInteger(field) => format!("wait cursor missing integer `{field}`"),
            FieldError::IntegerOutOfRange(field) => {
                format!("wait cursor `{field}` must be non-negative")
            }
            FieldError::MissingArray(field) => format!("wait cursor `{field}` must be an array"),
            FieldError::NonStringId(field) => {
                format!("wait cursor `{field}` must contain event id strings")
            }
            FieldError::InvalidId(field, text) => {
                format!("wait cursor invalid event id {text:?} in `{field}`")
            }
        })
    }
}
