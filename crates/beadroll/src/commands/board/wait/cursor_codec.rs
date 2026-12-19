#[cfg(test)]
mod tests;
mod threads;

use std::collections::{BTreeMap, BTreeSet};

use beadroll_core::board::{
    AwaitAnswerKind, BoardCursor, Digest128, ThreadStatus, is_valid_board_channel,
};
use beadroll_core::code::Code;
use beadroll_core::id::EventId;
use beadroll_core::json::{self, Format, Int, Object, Value};

use crate::commands::Failure;
use threads::{decode_watched_threads, encode_watched_thread};

pub(super) const WAIT_CURSOR_VERSION: u64 = 1;
pub(super) const MAX_WAIT_CURSOR_BYTES: usize = 16 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct BoardKey {
    pub(super) store_id: String,
    pub(super) generation: String,
}

impl BoardKey {
    pub(super) fn as_map_key(&self) -> String {
        format!("{}:{}", self.store_id, self.generation)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum WaitFilter {
    All,
    Inbox,
    Channel(String),
    Thread {
        store_id: String,
        generation: String,
        thread_uid: EventId,
    },
}

impl WaitFilter {
    pub(super) fn mode_name(&self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Inbox => "inbox",
            Self::Channel(_) => "channel",
            Self::Thread { .. } => "thread",
        }
    }
    pub(super) fn describe(&self) -> String {
        match self {
            Self::All => "all".to_owned(),
            Self::Inbox => "inbox".to_owned(),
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
pub(super) struct AwaitStateSnapshot {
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
pub(super) struct WatchedThreadState {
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
pub(super) struct BoardWatchState {
    pub(super) key: BoardKey,
    pub(super) caller_key: String,
    pub(super) cursor: BoardCursor,
    pub(super) watched_threads: BTreeMap<EventId, WatchedThreadState>,
}

impl BoardWatchState {
    pub(super) fn validate_caller(&self, expected: &str) -> Result<(), Failure> {
        if self.caller_key != expected {
            return Err(Failure::new(
                Code::Validation,
                format!(
                    "--cursor-file board entry caller {:?} does not match {expected:?}",
                    self.caller_key
                ),
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct WaitCursorFile {
    pub(super) version: u64,
    pub(super) caller_binding: String,
    pub(super) filter: WaitFilter,
    pub(super) boards: BTreeMap<BoardKey, BoardWatchState>,
}

pub(super) fn encode_wait_cursor_file(file: &WaitCursorFile) -> Result<Vec<u8>, Failure> {
    encode_wait_cursor_bounded(file, MAX_WAIT_CURSOR_BYTES)
}

fn encode_wait_cursor_bounded(file: &WaitCursorFile, max_bytes: usize) -> Result<Vec<u8>, Failure> {
    let mut boards_obj = Object::new();
    for (key, entry) in &file.boards {
        boards_obj.insert(key.as_map_key(), encode_board_entry(entry)?);
    }
    let mut root = Object::new();
    root.insert(
        "version".to_owned(),
        Value::Int(Int::from_u64(WAIT_CURSOR_VERSION)),
    );
    root.insert(
        "caller".to_owned(),
        Value::from(file.caller_binding.as_str()),
    );
    root.insert("filter".to_owned(), encode_filter(&file.filter));
    root.insert("boards".to_owned(), Value::from(boards_obj));
    let mut value = Value::from(root);
    if let Some(bytes) = write_if_fits(&value, max_bytes)? {
        return Ok(bytes);
    }
    if let Value::Object(root) = &mut value
        && let Some(Value::Object(boards)) = root.get_mut("boards")
    {
        for board in boards.values_mut() {
            if let Value::Object(entry) = board
                && let Some(cursor) = entry.get_mut("cursor")
            {
                BoardCursor::shed_encoded_dependencies(cursor);
            }
        }
    }
    if let Some(bytes) = write_if_fits(&value, max_bytes)? {
        return Ok(bytes);
    }
    Err(Failure::new(
        Code::Config,
        format!("wait cursor file exceeds maximum size of {max_bytes} bytes"),
    ))
}

fn write_if_fits(value: &Value, max_bytes: usize) -> Result<Option<Vec<u8>>, json::WriteError> {
    for format in [Format::INDENTED, Format::COMPACT] {
        let bytes = json::write(value, format)?.into_bytes();
        if bytes.len() <= max_bytes {
            return Ok(Some(bytes));
        }
    }
    Ok(None)
}

pub(super) fn decode_wait_cursor_file(bytes: &[u8]) -> Result<WaitCursorFile, Failure> {
    if std::str::from_utf8(bytes).is_err() {
        return Err(Failure::new(
            Code::Config,
            "wait cursor file is not valid UTF-8",
        ));
    }
    let parsed = json::parse_strict(bytes).map_err(|err| {
        Failure::new(Code::Config, format!("wait cursor JSON parse error: {err}"))
    })?;
    let Value::Object(obj) = parsed.value else {
        return Err(Failure::new(
            Code::Config,
            "wait cursor file root must be a JSON object",
        ));
    };
    let version = require_u64(&obj, "version")?;
    if version != WAIT_CURSOR_VERSION {
        return Err(Failure::new(
            Code::Config,
            format!("unsupported wait cursor file version {version}"),
        ));
    }
    let caller_binding = require_str(&obj, "caller")?.to_owned();
    if caller_binding.is_empty() {
        return Err(Failure::new(
            Code::Config,
            "wait cursor file `caller` must not be empty",
        ));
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
    let mut obj = Object::new();
    obj.insert("mode".to_owned(), Value::from(filter.mode_name()));
    match filter {
        WaitFilter::All | WaitFilter::Inbox => {}
        WaitFilter::Channel(ch) => {
            obj.insert("channel".to_owned(), Value::from(ch.as_str()));
        }
        WaitFilter::Thread {
            store_id,
            generation,
            thread_uid,
        } => {
            obj.insert("store_id".to_owned(), Value::from(store_id.as_str()));
            obj.insert("generation".to_owned(), Value::from(generation.as_str()));
            obj.insert("thread_uid".to_owned(), Value::from(thread_uid.to_string()));
        }
    }
    Value::from(obj)
}

fn decode_filter(val: Option<&Value>) -> Result<WaitFilter, Failure> {
    let Some(Value::Object(obj)) = val else {
        return Err(Failure::new(
            Code::Config,
            "wait cursor file `filter` must be an object",
        ));
    };
    match require_str(obj, "mode")? {
        "all" => Ok(WaitFilter::All),
        "inbox" => Ok(WaitFilter::Inbox),
        "channel" => {
            let ch = require_str(obj, "channel")?.to_owned();
            if !is_valid_board_channel(&ch) {
                return Err(Failure::new(
                    Code::Config,
                    format!("wait cursor file has invalid channel {ch:?}"),
                ));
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
        other => Err(Failure::new(
            Code::Config,
            format!("wait cursor file has unknown filter mode {other:?}"),
        )),
    }
}

fn encode_board_entry(entry: &BoardWatchState) -> Result<Value, Failure> {
    let cursor_val = entry.cursor.to_value().map_err(|err| {
        Failure::new(
            Code::Config,
            format!("invalid board cursor in wait cursor file: {err}"),
        )
    })?;
    let mut threads_obj = Object::new();
    for (&uid, state) in &entry.watched_threads {
        threads_obj.insert(uid.to_string(), encode_watched_thread(state));
    }
    let mut obj = Object::new();
    obj.insert(
        "store_id".to_owned(),
        Value::from(entry.key.store_id.as_str()),
    );
    obj.insert(
        "generation".to_owned(),
        Value::from(entry.key.generation.as_str()),
    );
    obj.insert("caller".to_owned(), Value::from(entry.caller_key.as_str()));
    obj.insert("cursor".to_owned(), cursor_val);
    obj.insert("watched_threads".to_owned(), Value::from(threads_obj));
    Ok(Value::from(obj))
}

fn decode_boards(val: Option<&Value>) -> Result<BTreeMap<BoardKey, BoardWatchState>, Failure> {
    let Some(Value::Object(map)) = val else {
        return Err(Failure::new(
            Code::Config,
            "wait cursor file `boards` must be an object",
        ));
    };
    let mut boards = BTreeMap::new();
    for (raw_key, entry_val) in map.iter() {
        let Value::Object(obj) = entry_val else {
            return Err(Failure::new(
                Code::Config,
                format!("wait cursor board entry {raw_key:?} must be an object"),
            ));
        };
        let store_id = require_str(obj, "store_id")?.to_owned();
        let generation = require_str(obj, "generation")?.to_owned();
        let key = BoardKey {
            store_id,
            generation,
        };
        if key.as_map_key() != *raw_key {
            return Err(Failure::new(
                Code::Config,
                format!("wait cursor board key {raw_key:?} does not match store_id/generation"),
            ));
        }
        let caller_key = require_str(obj, "caller")?.to_owned();
        let Some(Value::Object(cursor_obj)) = obj.get("cursor") else {
            return Err(Failure::new(
                Code::Config,
                format!("wait cursor board entry {raw_key:?} missing `cursor` object"),
            ));
        };
        let cursor = BoardCursor::decode_object(cursor_obj).map_err(|err| {
            Failure::new(
                Code::Config,
                format!("wait cursor board entry {raw_key:?} has invalid cursor: {err}"),
            )
        })?;
        if cursor.caller != caller_key {
            return Err(Failure::new(
                Code::Config,
                format!("wait cursor board entry {raw_key:?} caller mismatch"),
            ));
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

fn require_str<'a>(obj: &'a Object, field: &'static str) -> Result<&'a str, Failure> {
    obj.get(field).and_then(Value::as_str).ok_or_else(|| {
        Failure::new(
            Code::Config,
            format!("wait cursor missing string `{field}`"),
        )
    })
}

fn require_u64(obj: &Object, field: &'static str) -> Result<u64, Failure> {
    match obj.get(field) {
        Some(Value::Int(int)) => u64::try_from(int.as_i128()).map_err(|_| {
            Failure::new(
                Code::Config,
                format!("wait cursor `{field}` must be non-negative"),
            )
        }),
        _ => Err(Failure::new(
            Code::Config,
            format!("wait cursor missing integer `{field}`"),
        )),
    }
}

fn parse_id(text: &str, field: &'static str) -> Result<EventId, Failure> {
    EventId::parse(text).ok_or_else(|| {
        Failure::new(
            Code::Config,
            format!("wait cursor invalid event id {text:?} in `{field}`"),
        )
    })
}
