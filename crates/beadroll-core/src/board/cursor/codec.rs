use std::collections::{BTreeMap, BTreeSet};

use super::{BOARD_CURSOR_VERSION, BoardCaller, BoardCursor, DepDigest, HeadRef, ThreadCursor};
use crate::board::digest::Digest128;
use crate::board::grammar::BOARD_MAX_DEPS;
use crate::board::manifest::is_valid_board_handle;
use crate::id::EventId;
use crate::json::{self, Object, Value, WriteError};

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum CursorError {
    #[error("cursor file is not valid UTF-8")]
    InvalidUtf8,
    #[error("cursor JSON parse error: {0}")]
    Parse(String),
    #[error("invalid cursor field `{field}`: {reason}")]
    InvalidField { field: &'static str, reason: String },
    #[error("unsupported cursor version {0}")]
    UnsupportedVersion(u64),
    #[error("cursor exceeds maximum serialized size of {max_bytes} bytes")]
    TooLarge { max_bytes: usize },
    #[error("cursor JSON encode error: {0}")]
    Encode(#[from] WriteError),
}

impl BoardCursor {
    pub(super) fn board_caller(&self) -> Option<BoardCaller> {
        match validate_caller_and_handle(&self.caller, &self.handle).ok()? {
            Some((agent, thread)) => BoardCaller::by_session(agent, thread, &self.handle),
            None => BoardCaller::by_handle(&self.handle),
        }
    }

    pub fn validate(&self) -> Result<(), CursorError> {
        if self.version != BOARD_CURSOR_VERSION {
            return Err(CursorError::UnsupportedVersion(self.version));
        }
        validate_caller_and_handle(&self.caller, &self.handle)?;
        validate_head_list(&self.baseline_heads, "baseline_heads")?;
        for tc in self.threads.values() {
            validate_head_list(&tc.heads, "threads.heads")?;
        }
        Ok(())
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, CursorError> {
        if std::str::from_utf8(bytes).is_err() {
            return Err(CursorError::InvalidUtf8);
        }
        let parsed =
            json::parse_strict(bytes).map_err(|err| CursorError::Parse(err.to_string()))?;
        let Value::Object(obj) = parsed.value else {
            return Err(CursorError::InvalidField {
                field: "root",
                reason: "cursor must be a JSON object".to_owned(),
            });
        };
        Self::decode_object(&obj)
    }

    pub fn decode_object(obj: &Object) -> Result<Self, CursorError> {
        let version = require_u64(obj, "version")?;
        if version != BOARD_CURSOR_VERSION {
            return Err(CursorError::UnsupportedVersion(version));
        }
        let caller = require_str(obj, "caller")?.to_owned();
        let handle = require_str(obj, "handle")?.to_owned();
        validate_caller_and_handle(&caller, &handle)?;
        let last_used_ms = require_u64(obj, "last_used_ms")?;
        let baseline_heads = decode_head_list(obj.get("baseline_heads"), "baseline_heads")?;
        let unassigned_unknown =
            decode_id_set(obj.get("unassigned_unknown"), "unassigned_unknown")?;
        let unassigned_unknown_overflow_digest = optional_digest(
            obj.get("unassigned_unknown_overflow_digest"),
            "unassigned_unknown_overflow_digest",
        )?;
        let threads = decode_threads(obj.get("threads"))?;
        Ok(Self {
            version,
            caller,
            handle,
            last_used_ms,
            baseline_heads,
            unassigned_unknown,
            unassigned_unknown_overflow_digest,
            threads,
        })
    }
}

fn validate_caller_and_handle<'a>(
    caller: &'a str,
    handle: &str,
) -> Result<Option<(&'a str, &'a str)>, CursorError> {
    if !is_valid_board_handle(handle) {
        return Err(CursorError::InvalidField {
            field: "handle",
            reason: format!("invalid board handle {handle:?}"),
        });
    }
    if let Some(rest) = caller.strip_prefix("handle:") {
        if rest != handle {
            return Err(CursorError::InvalidField {
                field: "caller",
                reason: "handle caller key must match `handle`".to_owned(),
            });
        }
        return Ok(None);
    }
    if let Some(rest) = caller.strip_prefix("session:") {
        let Some((agent, tail)) = rest.split_once(':') else {
            return Err(CursorError::InvalidField {
                field: "caller",
                reason: "session caller key must have `session:<agent>:<thread>:<handle>`"
                    .to_owned(),
            });
        };
        let suffix = format!(":{handle}");
        let Some(thread) = tail.strip_suffix(&suffix) else {
            return Err(CursorError::InvalidField {
                field: "caller",
                reason: "session caller key must end with `:<handle>`".to_owned(),
            });
        };
        if agent.is_empty() || thread.is_empty() {
            return Err(CursorError::InvalidField {
                field: "caller",
                reason: "session caller agent and thread must be non-empty".to_owned(),
            });
        }
        return Ok(Some((agent, thread)));
    }
    Err(CursorError::InvalidField {
        field: "caller",
        reason: "caller must start with `handle:` or `session:`".to_owned(),
    })
}

fn validate_head_list(heads: &[HeadRef], field: &'static str) -> Result<(), CursorError> {
    let mut seen = BTreeSet::new();
    for head in heads {
        if !seen.insert(head.id) {
            return Err(CursorError::InvalidField {
                field,
                reason: format!("duplicate head id {}", head.id),
            });
        }
        if head.deps.len() > BOARD_MAX_DEPS {
            return Err(CursorError::InvalidField {
                field,
                reason: format!("head {} exceeds max dep count {BOARD_MAX_DEPS}", head.id),
            });
        }
        let mut seen_deps = BTreeSet::new();
        for dep in &head.deps {
            if dep.id == head.id {
                return Err(CursorError::InvalidField {
                    field,
                    reason: format!("head {} cannot list itself as a dep", head.id),
                });
            }
            if !seen_deps.insert(dep.id) {
                return Err(CursorError::InvalidField {
                    field,
                    reason: format!("head {} has duplicate dep {}", head.id, dep.id),
                });
            }
        }
    }
    Ok(())
}

fn require_str<'a>(obj: &'a Object, field: &'static str) -> Result<&'a str, CursorError> {
    obj.get(field)
        .and_then(Value::as_str)
        .ok_or_else(|| CursorError::InvalidField {
            field,
            reason: "missing or non-string".to_owned(),
        })
}

fn require_u64(obj: &Object, field: &'static str) -> Result<u64, CursorError> {
    match obj.get(field) {
        Some(Value::Int(int)) => {
            u64::try_from(int.as_i128()).map_err(|_| CursorError::InvalidField {
                field,
                reason: "must be a non-negative u64".to_owned(),
            })
        }
        _ => Err(CursorError::InvalidField {
            field,
            reason: "missing or non-integer".to_owned(),
        }),
    }
}

fn parse_id(text: &str, field: &'static str) -> Result<EventId, CursorError> {
    EventId::parse(text).ok_or_else(|| CursorError::InvalidField {
        field,
        reason: format!("invalid event id {text:?}"),
    })
}

fn parse_digest(text: &str, field: &'static str) -> Result<Digest128, CursorError> {
    Digest128::from_hex(text).ok_or_else(|| CursorError::InvalidField {
        field,
        reason: format!("invalid 32-hex ancestry digest {text:?}"),
    })
}

fn optional_digest(
    value: Option<&Value>,
    field: &'static str,
) -> Result<Option<Digest128>, CursorError> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Str(text)) => Ok(Some(parse_digest(text, field)?)),
        Some(_) => Err(CursorError::InvalidField {
            field,
            reason: "must be a 32-hex string or null".to_owned(),
        }),
    }
}

fn decode_head_list(
    value: Option<&Value>,
    field: &'static str,
) -> Result<Vec<HeadRef>, CursorError> {
    let Some(Value::Array(items)) = value else {
        return Err(CursorError::InvalidField {
            field,
            reason: "must be an array".to_owned(),
        });
    };
    let mut heads = Vec::with_capacity(items.len());
    for item in items {
        let Value::Object(obj) = item else {
            return Err(CursorError::InvalidField {
                field,
                reason: "each head entry must be an object".to_owned(),
            });
        };
        let id = parse_id(require_str(obj, "id")?, field)?;
        let ancestry_digest = parse_digest(require_str(obj, "ancestry_digest")?, field)?;
        let Some(Value::Array(dep_items)) = obj.get("deps") else {
            return Err(CursorError::InvalidField {
                field,
                reason: "head `deps` must be an array".to_owned(),
            });
        };
        if dep_items.len() > BOARD_MAX_DEPS {
            return Err(CursorError::InvalidField {
                field,
                reason: format!("head {id} exceeds max dep count {BOARD_MAX_DEPS}"),
            });
        }
        let mut deps = Vec::with_capacity(dep_items.len());
        for dep_val in dep_items {
            let Value::Object(dep_obj) = dep_val else {
                return Err(CursorError::InvalidField {
                    field,
                    reason: "each dep entry must be an object".to_owned(),
                });
            };
            let dep_id = parse_id(require_str(dep_obj, "id")?, field)?;
            let dep_digest = parse_digest(require_str(dep_obj, "ancestry_digest")?, field)?;
            deps.push(DepDigest {
                id: dep_id,
                ancestry_digest: dep_digest,
            });
        }
        deps.sort_unstable();
        heads.push(HeadRef {
            id,
            deps,
            ancestry_digest,
        });
    }
    heads.sort_unstable_by_key(|h| h.id);
    validate_head_list(&heads, field)?;
    Ok(heads)
}

fn decode_id_set(
    value: Option<&Value>,
    field: &'static str,
) -> Result<BTreeSet<EventId>, CursorError> {
    let Some(Value::Array(items)) = value else {
        return Err(CursorError::InvalidField {
            field,
            reason: "must be an array".to_owned(),
        });
    };
    let mut out = BTreeSet::new();
    for item in items {
        let Some(text) = item.as_str() else {
            return Err(CursorError::InvalidField {
                field,
                reason: "entries must be event id strings".to_owned(),
            });
        };
        out.insert(parse_id(text, field)?);
    }
    Ok(out)
}

fn decode_threads(value: Option<&Value>) -> Result<BTreeMap<EventId, ThreadCursor>, CursorError> {
    let Some(Value::Object(map)) = value else {
        return Err(CursorError::InvalidField {
            field: "threads",
            reason: "must be an object".to_owned(),
        });
    };
    let mut threads = BTreeMap::new();
    for (key, entry) in map.iter() {
        let thread_uid = parse_id(key, "threads")?;
        let Value::Object(tc_obj) = entry else {
            return Err(CursorError::InvalidField {
                field: "threads",
                reason: format!("thread entry {key:?} must be an object"),
            });
        };
        let heads = decode_head_list(tc_obj.get("heads"), "threads.heads")?;
        let deferred_retracted =
            decode_id_set(tc_obj.get("deferred_retracted"), "deferred_retracted")?;
        let deferred_unknown = decode_id_set(tc_obj.get("deferred_unknown"), "deferred_unknown")?;
        let retracted_overflow_digest = optional_digest(
            tc_obj.get("retracted_overflow_digest"),
            "retracted_overflow_digest",
        )?;
        let unknown_overflow_digest = optional_digest(
            tc_obj.get("unknown_overflow_digest"),
            "unknown_overflow_digest",
        )?;
        threads.insert(
            thread_uid,
            ThreadCursor {
                heads,
                deferred_retracted,
                deferred_unknown,
                retracted_overflow_digest,
                unknown_overflow_digest,
            },
        );
    }
    Ok(threads)
}
