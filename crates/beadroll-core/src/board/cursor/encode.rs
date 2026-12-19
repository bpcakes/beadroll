use std::borrow::Cow;
use std::collections::BTreeSet;

use super::{BOARD_CURSOR_VERSION, BoardCursor, CursorError, DepDigest, HeadRef, ThreadCursor};
use crate::id::EventId;
use crate::json::{self, Format, Int, Object, Value, WriteError};

impl BoardCursor {
    pub fn to_value(&self) -> Result<Value, CursorError> {
        self.validate()?;
        let mut threads_obj = Object::new();
        for (&thread_uid, tc) in &self.threads {
            threads_obj.insert(thread_uid.to_string(), encode_thread_cursor(tc));
        }
        let mut obj = Object::new();
        obj.insert(
            "version".to_owned(),
            Value::Int(Int::from_u64(BOARD_CURSOR_VERSION)),
        );
        obj.insert("caller".to_owned(), Value::from(self.caller.as_str()));
        obj.insert("handle".to_owned(), Value::from(self.handle.as_str()));
        obj.insert(
            "last_used_ms".to_owned(),
            Value::Int(Int::from_u64(self.last_used_ms)),
        );
        obj.insert(
            "baseline_heads".to_owned(),
            encode_head_list(&self.baseline_heads),
        );
        obj.insert(
            "unassigned_unknown".to_owned(),
            encode_id_set(&self.unassigned_unknown),
        );
        if let Some(digest) = self.unassigned_unknown_overflow_digest {
            obj.insert(
                "unassigned_unknown_overflow_digest".to_owned(),
                Value::from(digest.to_hex()),
            );
        }
        obj.insert("threads".to_owned(), Value::from(threads_obj));
        Ok(Value::from(obj))
    }

    /// Clear optional dependency hints in a value produced by `to_value`. Validated heads and
    /// deferred state survive, but losing a head later may cause conservative redelivery.
    pub(in super::super) fn shed_encoded_dependencies(value: &mut Value) -> bool {
        let Value::Object(cursor) = value else {
            return false;
        };
        let mut changed = clear_head_deps(cursor.get_mut("baseline_heads"));
        if let Some(Value::Object(threads)) = cursor.get_mut("threads") {
            for thread in threads.values_mut() {
                if let Value::Object(fields) = thread {
                    changed |= clear_head_deps(fields.get_mut("heads"));
                }
            }
        }
        changed
    }

    pub fn encode(&self) -> Result<Vec<u8>, CursorError> {
        Ok(json::write(&self.to_value()?, Format::INDENTED)?.into_bytes())
    }

    /// Return the persisted cursor and its bytes without evicting heads or deferred state.
    /// Compact JSON is tried before shedding optional dependency hints. Ancestry digests still
    /// validate each head, but losing a head later may cause conservative redelivery.
    pub fn encode_bounded(mut self, max_bytes: usize) -> Result<(Self, Vec<u8>), CursorError> {
        let bytes = write_bounded_cursor(self.to_value()?, max_bytes, |value| {
            if !Self::shed_encoded_dependencies(value) {
                return false;
            }
            let per_thread = self.threads.values_mut().flat_map(|tc| &mut tc.heads);
            for head in self.baseline_heads.iter_mut().chain(per_thread) {
                head.deps.clear();
            }
            true
        })?
        .ok_or(CursorError::TooLarge { max_bytes })?;
        Ok((self, bytes))
    }
}

/// Prefer readable JSON, then compact JSON, before shedding optional dependency hints.
pub(in super::super) fn write_bounded_cursor(
    mut value: Value,
    max_bytes: usize,
    shed_deps: impl FnOnce(&mut Value) -> bool,
) -> Result<Option<Vec<u8>>, WriteError> {
    if let Some(bytes) = write_if_fits(&value, max_bytes)? {
        return Ok(Some(bytes));
    }
    if !shed_deps(&mut value) {
        return Ok(None);
    }
    write_if_fits(&value, max_bytes)
}

fn write_if_fits(value: &Value, max_bytes: usize) -> Result<Option<Vec<u8>>, WriteError> {
    for format in [Format::INDENTED, Format::COMPACT] {
        let bytes = json::write(value, format)?.into_bytes();
        if bytes.len() <= max_bytes {
            return Ok(Some(bytes));
        }
    }
    Ok(None)
}

fn clear_head_deps(heads: Option<&mut Value>) -> bool {
    let mut changed = false;
    if let Some(Value::Array(heads)) = heads {
        for head in heads {
            if let Value::Object(fields) = head
                && let Some(Value::Array(deps)) = fields.get_mut("deps")
            {
                changed |= !deps.is_empty();
                deps.clear();
            }
        }
    }
    changed
}

fn encode_head_list(heads: &[HeadRef]) -> Value {
    if heads.is_sorted_by_key(|head| head.id) {
        return Value::Array(heads.iter().map(encode_head).collect());
    }
    let mut sorted: Vec<&HeadRef> = heads.iter().collect();
    sorted.sort_unstable_by_key(|h| h.id);
    Value::Array(sorted.into_iter().map(encode_head).collect())
}

fn encode_head(head: &HeadRef) -> Value {
    let mut deps: Cow<'_, [DepDigest]> = Cow::Borrowed(&head.deps);
    if !deps.is_sorted() {
        deps.to_mut().sort_unstable();
    }
    let encoded_deps: Vec<Value> = deps
        .iter()
        .map(|dep| {
            let mut obj = Object::new();
            obj.insert("id".to_owned(), Value::from(dep.id.to_string()));
            obj.insert(
                "ancestry_digest".to_owned(),
                Value::from(dep.ancestry_digest.to_hex()),
            );
            Value::from(obj)
        })
        .collect();
    let mut obj = Object::new();
    obj.insert("id".to_owned(), Value::from(head.id.to_string()));
    obj.insert("deps".to_owned(), Value::Array(encoded_deps));
    obj.insert(
        "ancestry_digest".to_owned(),
        Value::from(head.ancestry_digest.to_hex()),
    );
    Value::from(obj)
}

fn encode_id_set(ids: &BTreeSet<EventId>) -> Value {
    Value::Array(ids.iter().map(|id| Value::from(id.to_string())).collect())
}

fn encode_thread_cursor(tc: &ThreadCursor) -> Value {
    let mut obj = Object::new();
    obj.insert("heads".to_owned(), encode_head_list(&tc.heads));
    obj.insert(
        "deferred_retracted".to_owned(),
        encode_id_set(&tc.deferred_retracted),
    );
    obj.insert(
        "deferred_unknown".to_owned(),
        encode_id_set(&tc.deferred_unknown),
    );
    if let Some(digest) = tc.retracted_overflow_digest {
        obj.insert(
            "retracted_overflow_digest".to_owned(),
            Value::from(digest.to_hex()),
        );
    }
    if let Some(digest) = tc.unknown_overflow_digest {
        obj.insert(
            "unknown_overflow_digest".to_owned(),
            Value::from(digest.to_hex()),
        );
    }
    Value::from(obj)
}
