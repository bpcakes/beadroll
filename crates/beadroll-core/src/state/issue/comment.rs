use std::sync::Arc;

use crate::id::EventId;
use crate::json::{Int, Object, Value};
use crate::time::event_time;

#[derive(Clone, Debug, PartialEq)]
pub enum Comment {
    Native {
        uid: EventId,
        seq: u64,
        author: Arc<str>,
        by: Option<Arc<str>>,
        text: String,
        where_: Option<Arc<Value>>,
    },
    Imported(Object),
}

impl Comment {
    pub fn to_value(&self) -> Object {
        match self {
            Comment::Native { .. } => {
                let mut out = Object::new();
                for key in Comment::NATIVE {
                    if let Some(value) = self.get(key) {
                        out.insert(key.into(), value);
                    }
                }
                out
            }
            Comment::Imported(members) => members.clone(),
        }
    }

    pub(crate) fn writer(&self) -> Option<&Arc<str>> {
        match self {
            Comment::Native { author, by, .. } => Some(by.as_ref().unwrap_or(author)),
            Comment::Imported(_) => None,
        }
    }

    pub(crate) fn uid(&self) -> Option<EventId> {
        match self {
            Comment::Native { uid, .. } => Some(*uid),
            Comment::Imported(_) => None,
        }
    }

    const NATIVE: [&'static str; 6] = ["uid", "seq", "author", "text", "created_at", "where"];

    pub fn get(&self, key: &str) -> Option<Value> {
        let (uid, seq, author, text, where_) = match self {
            Comment::Native {
                uid,
                seq,
                author,
                text,
                where_,
                ..
            } => (uid, seq, author, text, where_),
            Comment::Imported(members) => return members.get(key).cloned(),
        };
        match key {
            "uid" => Some(Value::from(uid.to_string())),
            "seq" => Some(Value::Int(Int::from(
                i64::try_from(*seq).unwrap_or(i64::MAX),
            ))),
            "author" => Some(Value::from(&**author)),
            "text" => Some(Value::from(text.as_str())),
            "created_at" => Some(Value::from(event_time(uid.millis()))),
            "where" => where_.as_ref().map(|place| Value::clone(place)),
            _ => None,
        }
    }
}
