use std::cmp::Ordering;
use std::fmt;

use crate::event::Field;
use crate::id::EventId;
use crate::json::{Int, Object, Value};
use crate::state::{Dangling, Target};

#[derive(Clone, Debug)]
pub enum IntegerField {
    Bool(bool),
    Int(Int),
}

impl IntegerField {
    pub fn read(value: &Value) -> Option<IntegerField> {
        match value {
            Value::Bool(flag) => Some(IntegerField::Bool(*flag)),
            Value::Int(int) => Some(IntegerField::Int(int.clone())),
            _ => None,
        }
    }

    pub fn number(&self) -> Int {
        match self {
            IntegerField::Bool(flag) => Int::from(i64::from(*flag)),
            IntegerField::Int(int) => int.clone(),
        }
    }

    pub(crate) fn is_zero(&self) -> bool {
        self.number() == Int::from(0)
    }
}

impl From<i64> for IntegerField {
    fn from(value: i64) -> IntegerField {
        IntegerField::Int(Int::from(value))
    }
}

impl PartialEq for IntegerField {
    fn eq(&self, other: &IntegerField) -> bool {
        self.number() == other.number()
    }
}

impl Eq for IntegerField {}

impl PartialOrd for IntegerField {
    fn partial_cmp(&self, other: &IntegerField) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for IntegerField {
    fn cmp(&self, other: &IntegerField) -> Ordering {
        self.number().cmp(&other.number())
    }
}

impl fmt::Display for IntegerField {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.number())
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Create {
    pub key: String,
    pub fields: Vec<(Field, Value)>,
    pub labels: Vec<String>,
    pub extra: Object,
    pub comments: Vec<Object>,
    pub dangling: Vec<Dangling>,
    pub imported: bool,
    pub parent: Option<EventId>,
}

pub const CONFIRMED: &str = "online";

pub const PROVISIONAL: &str = "offline";

#[derive(Clone, Debug, PartialEq)]
pub struct Claiming {
    pub mode: Option<String>,
    pub takeover: Option<Target>,
    pub reason: Option<String>,
    pub generation: Option<IntegerField>,
}

impl Claiming {
    pub fn provisional(&self) -> bool {
        self.mode.as_deref() == Some(PROVISIONAL)
    }

    pub fn takeover_of(&self) -> Option<&Target> {
        self.takeover.as_ref().filter(|named| !named.is_empty())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ending {
    pub claim: Option<Target>,
    pub reason: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DepRemoval {
    Key(String),
    To(Target),
    MissingTarget,
}

impl DepRemoval {
    fn read(data: &mut Object) -> Self {
        // Format 1 replay gives a nonempty key precedence even when to is also present.
        if let Some(key) = text(data, "key").filter(|key| !key.is_empty()) {
            Self::Key(key)
        } else if let Some(to) = text(data, "to").filter(|to| !to.is_empty()) {
            Self::To(Target::from_string(to))
        } else {
            Self::MissingTarget
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Op {
    Init {
        prefix: Option<Box<Value>>,
        name: Option<Box<Value>>,
    },
    Create(Box<Create>),
    Set(Vec<(Field, Value)>),
    Claim(Box<Claiming>),
    Release(Ending),
    Close(Ending),
    Reopen {
        reason: Option<String>,
    },
    Delete(Ending),
    Comment {
        text: String,
        author: Option<String>,
    },
    DepAdd {
        to: Target,
        kind: Option<String>,
        meta: Box<Object>,
    },
    DepRemove {
        target: DepRemoval,
        kind: Option<String>,
    },
    LabelAdd(Vec<String>),
    LabelRemove(Vec<String>),
    LabelSet(Vec<String>),
    Quarantined,
    Invalid,
    Unknown(String),
}

fn take(data: &mut Object, key: &str) -> Option<Value> {
    data.swap_remove(key)
}

fn text(data: &mut Object, key: &str) -> Option<String> {
    match take(data, key) {
        Some(Value::Str(text)) => Some(text),
        _ => None,
    }
}

fn object(data: &mut Object, key: &str) -> Object {
    match take(data, key) {
        Some(Value::Object(members)) => *members,
        _ => Object::new(),
    }
}

fn items(data: &mut Object, key: &str) -> Vec<Value> {
    match take(data, key) {
        Some(Value::Array(items)) => items,
        _ => Vec::new(),
    }
}

fn strings(data: &mut Object, key: &str) -> Vec<String> {
    items(data, key)
        .into_iter()
        .filter_map(|item| match item {
            Value::Str(text) => Some(text),
            _ => None,
        })
        .collect()
}

fn fields(data: &mut Object) -> Vec<(Field, Value)> {
    object(data, "fields")
        .into_iter()
        .filter_map(|(name, value)| Some((Field::from_name(&name)?, value)))
        .collect()
}

fn ending(data: &mut Object) -> Ending {
    Ending {
        claim: text(data, "claim").map(Target::from_string),
        reason: text(data, "reason"),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum OpName {
    Init,
    Create,
    Set,
    Claim,
    Release,
    Close,
    Reopen,
    Delete,
    Comment,
    DepAdd,
    DepRemove,
    LabelAdd,
    LabelRemove,
    LabelSet,
}

impl OpName {
    pub(crate) const ALL: [OpName; 14] = [
        OpName::Init,
        OpName::Create,
        OpName::Set,
        OpName::Claim,
        OpName::Release,
        OpName::Close,
        OpName::Reopen,
        OpName::Delete,
        OpName::Comment,
        OpName::DepAdd,
        OpName::DepRemove,
        OpName::LabelAdd,
        OpName::LabelRemove,
        OpName::LabelSet,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            OpName::Init => "init",
            OpName::Create => "create",
            OpName::Set => "set",
            OpName::Claim => "claim",
            OpName::Release => "release",
            OpName::Close => "close",
            OpName::Reopen => "reopen",
            OpName::Delete => "delete",
            OpName::Comment => "comment",
            OpName::DepAdd => "dep_add",
            OpName::DepRemove => "dep_remove",
            OpName::LabelAdd => "label_add",
            OpName::LabelRemove => "label_remove",
            OpName::LabelSet => "label_set",
        }
    }

    pub fn from_name(name: &str) -> Option<OpName> {
        OpName::ALL.into_iter().find(|op| op.as_str() == name)
    }

    pub(crate) fn index(self) -> usize {
        self as usize
    }
}

impl fmt::Display for OpName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Op {
    pub fn name(&self) -> &str {
        match self {
            Op::Quarantined => "quarantined",
            Op::Invalid => "invalid",
            Op::Unknown(name) => name,
            known => known.kind().map_or_default(OpName::as_str),
        }
    }

    pub(crate) fn kind(&self) -> Option<OpName> {
        Some(match self {
            Op::Init { .. } => OpName::Init,
            Op::Create(_) => OpName::Create,
            Op::Set(_) => OpName::Set,
            Op::Claim(_) => OpName::Claim,
            Op::Release(_) => OpName::Release,
            Op::Close(_) => OpName::Close,
            Op::Reopen { .. } => OpName::Reopen,
            Op::Delete(_) => OpName::Delete,
            Op::Comment { .. } => OpName::Comment,
            Op::DepAdd { .. } => OpName::DepAdd,
            Op::DepRemove { .. } => OpName::DepRemove,
            Op::LabelAdd(_) => OpName::LabelAdd,
            Op::LabelRemove(_) => OpName::LabelRemove,
            Op::LabelSet(_) => OpName::LabelSet,
            Op::Quarantined | Op::Invalid | Op::Unknown(_) => return None,
        })
    }

    pub fn read(name: &str, mut data: Object) -> Op {
        let data = &mut data;
        let present = |data: &mut Object, key: &str| {
            take(data, key).filter(|v| *v != Value::Null).map(Box::new)
        };
        let Some(op) = OpName::from_name(name) else {
            return Op::Unknown(name.to_owned());
        };
        match op {
            OpName::Init => Op::Init {
                prefix: present(data, "prefix"),
                name: present(data, "name"),
            },
            OpName::Create => Op::Create(Box::new(Create {
                key: text(data, "key").unwrap_or_default(),
                fields: fields(data),
                labels: strings(data, "labels"),
                extra: object(data, "extra"),
                comments: items(data, "comments")
                    .into_iter()
                    .filter_map(|c| match c {
                        Value::Object(members) => Some(*members),
                        _ => None,
                    })
                    .collect(),
                dangling: items(data, "dangling")
                    .into_iter()
                    .filter_map(Dangling::from_value)
                    .collect(),
                imported: data.get("imported").is_some_and(Value::truthy),
                parent: text(data, "parent").as_deref().and_then(EventId::parse),
            })),
            OpName::Set => Op::Set(fields(data)),
            OpName::Claim => Op::Claim(Box::new(Claiming {
                mode: text(data, "mode"),
                takeover: text(data, "takeover").map(Target::from_string),
                reason: text(data, "reason"),
                generation: data.get("generation").and_then(IntegerField::read),
            })),
            OpName::Release => Op::Release(ending(data)),
            OpName::Close => Op::Close(ending(data)),
            OpName::Reopen => Op::Reopen {
                reason: text(data, "reason"),
            },
            OpName::Delete => Op::Delete(ending(data)),
            OpName::Comment => Op::Comment {
                text: text(data, "text").unwrap_or_default(),
                author: text(data, "author"),
            },
            OpName::DepAdd => Op::DepAdd {
                to: Target::from_string(text(data, "to").unwrap_or_default()),
                kind: text(data, "type"),
                meta: Box::new(object(data, "meta")),
            },
            OpName::DepRemove => Op::DepRemove {
                target: DepRemoval::read(data),
                kind: text(data, "type"),
            },
            OpName::LabelAdd => Op::LabelAdd(strings(data, "labels")),
            OpName::LabelRemove => Op::LabelRemove(strings(data, "labels")),
            OpName::LabelSet => Op::LabelSet(strings(data, "labels")),
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::event::payload_problem_of;
    use crate::json::{Object, parse};
    use crate::state::Target;

    use super::{DepRemoval, Op, OpName};

    #[test]
    fn admitted_dependency_removals_use_a_nonempty_key_before_to() {
        let by_key = || DepRemoval::Key("ex-wait".into());
        let by_to = || DepRemoval::To(Target::of("ex-live"));
        for (raw, expected) in [
            (r#"{"key":"ex-wait"}"#, by_key()),
            (r#"{"to":"ex-live","key":"ex-wait"}"#, by_key()),
            (r#"{"to":"ex-live"}"#, by_to()),
            (r#"{"to":"ex-live","key":null}"#, by_to()),
            (r#"{"to":"ex-live","key":""}"#, by_to()),
        ] {
            let value = parse(raw.as_bytes()).unwrap().value;
            let data = value.as_object().unwrap();
            assert_eq!(
                payload_problem_of("dep_remove", Some(data), None, None),
                None,
                "{raw}"
            );
            assert_eq!(
                Op::read("dep_remove", data.clone()),
                Op::DepRemove {
                    target: expected,
                    kind: None
                },
                "{raw}"
            );
        }
    }

    #[test]
    fn a_valid_removal_key_does_not_excuse_an_invalid_to() {
        for raw in [
            r#"{"to":"","key":"ex-wait"}"#,
            r#"{"to":null,"key":"ex-wait"}"#,
        ] {
            let value = parse(raw.as_bytes()).unwrap().value;
            let problem = payload_problem_of("dep_remove", value.as_object(), None, None);
            assert_eq!(
                problem.as_deref(),
                Some("dep_remove event has no valid target"),
                "{raw}"
            );
        }
    }

    #[test]
    fn every_operation_is_read_back_from_its_name() {
        for op in OpName::ALL {
            assert_eq!(OpName::from_name(op.as_str()), Some(op));
            let read = Op::read(op.as_str(), Object::new());
            assert_eq!((read.kind(), read.name()), (Some(op), op.as_str()));
        }
        for stand_in in ["quarantined", "invalid", "rename", ""] {
            assert_eq!(OpName::from_name(stand_in), None, "{stand_in:?}");
            assert_eq!(
                Op::read(stand_in, Object::new()).kind(),
                None,
                "{stand_in:?}"
            );
        }
    }
}
