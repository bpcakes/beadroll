use std::borrow::Cow;

use super::fields::encode_ids;
use super::{BOARD_CURSOR_VERSION, BoardCursor, CursorError, DepDigest, HeadRef, ThreadCursor};
use crate::json::{self, Fields, Format, Int, Object, Value, WriteError};

impl BoardCursor {
    pub fn to_value(&self) -> Result<Value, CursorError> {
        self.validate()?;
        let mut threads_obj = Object::new();
        for (&thread_uid, tc) in &self.threads {
            threads_obj.insert(thread_uid.to_string(), encode_thread_cursor(tc));
        }
        Ok(Fields::new()
            .with("version", Int::from_u64(BOARD_CURSOR_VERSION))
            .with("caller", self.caller.as_str())
            .with("handle", self.handle.as_str())
            .with("last_used_ms", Int::from_u64(self.last_used_ms))
            .with("baseline_heads", encode_head_list(&self.baseline_heads))
            .with("unassigned_unknown", encode_ids(&self.unassigned_unknown))
            .with_some(
                "unassigned_unknown_overflow_digest",
                self.unassigned_unknown_overflow_digest.map(|d| d.to_hex()),
            )
            .with("threads", threads_obj)
            .into_value())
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
            self.clear_dependency_hints();
            true
        })?
        .ok_or(CursorError::TooLarge { max_bytes })?;
        Ok((self, bytes))
    }

    pub(in super::super) fn clear_dependency_hints(&mut self) {
        let per_thread = self.threads.values_mut().flat_map(|tc| &mut tc.heads);
        for head in self.baseline_heads.iter_mut().chain(per_thread) {
            head.deps.clear();
        }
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
            Fields::new()
                .with("id", dep.id)
                .with("ancestry_digest", dep.ancestry_digest.to_hex())
                .into_value()
        })
        .collect();
    Fields::new()
        .with("id", head.id)
        .with("deps", Value::Array(encoded_deps))
        .with("ancestry_digest", head.ancestry_digest.to_hex())
        .into_value()
}

fn encode_thread_cursor(tc: &ThreadCursor) -> Value {
    Fields::new()
        .with("heads", encode_head_list(&tc.heads))
        .with("deferred_retracted", encode_ids(&tc.deferred_retracted))
        .with("deferred_unknown", encode_ids(&tc.deferred_unknown))
        .with_some(
            "retracted_overflow_digest",
            tc.retracted_overflow_digest.map(|d| d.to_hex()),
        )
        .with_some(
            "unknown_overflow_digest",
            tc.unknown_overflow_digest.map(|d| d.to_hex()),
        )
        .into_value()
}
