use crate::event::BLOCKS;
use crate::json::{Object, Value};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum RawType {
    Absent,
    Null,
    Text(String),
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Member {
    DependsOnId,
    Type,
    CreatedAt,
    CreatedBy,
    Metadata,
    ThreadId,
    Extra(String, Value),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Dangling {
    pub(crate) depends_on_id: String,
    pub(crate) raw_type: RawType,
    pub(crate) created_at: Option<Value>,
    pub(crate) created_by: Option<Value>,
    pub(crate) metadata: Option<Value>,
    pub(crate) thread_id: Option<Value>,
    pub(crate) order: Vec<Member>,
}

impl Dangling {
    pub(super) const TAKEN: Self = Self {
        depends_on_id: String::new(),
        raw_type: RawType::Absent,
        created_at: None,
        created_by: None,
        metadata: None,
        thread_id: None,
        order: Vec::new(),
    };

    pub(super) fn is_taken(&self) -> bool {
        self.order.is_empty()
    }

    pub(crate) fn valid_value(item: &Value) -> bool {
        let Value::Object(dep) = item else {
            return false;
        };
        matches!(dep.get("depends_on_id"), Some(Value::Str(target)) if !target.is_empty())
            && matches!(dep.get("type"), None | Some(Value::Null | Value::Str(_)))
    }

    pub fn from_value(item: Value) -> Option<Dangling> {
        match item {
            Value::Object(members) => Self::from_object(*members),
            _ => None,
        }
    }

    pub fn from_object(members: Object) -> Option<Dangling> {
        let mut depends_on_id = None;
        let mut raw_type = RawType::Absent;
        let mut created_at = None;
        let mut created_by = None;
        let mut metadata = None;
        let mut thread_id = None;
        let mut order = Vec::with_capacity(members.len());
        for (name, value) in members {
            let member = match name.as_str() {
                "depends_on_id" => match value {
                    Value::Str(target) if !target.is_empty() => {
                        depends_on_id = Some(target);
                        Member::DependsOnId
                    }
                    _ => return None,
                },
                "type" => match value {
                    Value::Null => {
                        raw_type = RawType::Null;
                        Member::Type
                    }
                    Value::Str(text) => {
                        raw_type = RawType::Text(text);
                        Member::Type
                    }
                    _ => return None,
                },
                "created_at" => {
                    created_at = Some(value);
                    Member::CreatedAt
                }
                "created_by" => {
                    created_by = Some(value);
                    Member::CreatedBy
                }
                "metadata" => {
                    metadata = Some(value);
                    Member::Metadata
                }
                "thread_id" => {
                    thread_id = Some(value);
                    Member::ThreadId
                }
                _ => Member::Extra(name, value),
            };
            order.push(member);
        }
        Some(Dangling {
            depends_on_id: depends_on_id?,
            raw_type,
            created_at,
            created_by,
            metadata,
            thread_id,
            order,
        })
    }

    pub fn depends_on_id(&self) -> &str {
        &self.depends_on_id
    }

    pub fn kind(&self) -> &str {
        match &self.raw_type {
            RawType::Text(text) if !text.is_empty() => text.as_str(),
            RawType::Absent | RawType::Null | RawType::Text(_) => BLOCKS,
        }
    }

    pub fn created_at(&self) -> Option<&Value> {
        self.created_at.as_ref()
    }

    pub fn created_by(&self) -> Option<&Value> {
        self.created_by.as_ref()
    }

    pub fn metadata(&self) -> Option<&Value> {
        self.metadata.as_ref()
    }

    pub fn thread_id(&self) -> Option<&Value> {
        self.thread_id.as_ref()
    }

    pub fn to_object(&self) -> Object {
        let mut out = Object::with_capacity(self.order.len());
        for member in &self.order {
            match member {
                Member::DependsOnId => {
                    out.insert(
                        "depends_on_id".into(),
                        Value::from(self.depends_on_id.as_str()),
                    );
                }
                Member::Type => match &self.raw_type {
                    RawType::Null => {
                        out.insert("type".into(), Value::Null);
                    }
                    RawType::Text(text) => {
                        out.insert("type".into(), Value::from(text.as_str()));
                    }
                    RawType::Absent => {}
                },
                Member::CreatedAt => {
                    if let Some(value) = &self.created_at {
                        out.insert("created_at".into(), value.clone());
                    }
                }
                Member::CreatedBy => {
                    if let Some(value) = &self.created_by {
                        out.insert("created_by".into(), value.clone());
                    }
                }
                Member::Metadata => {
                    if let Some(value) = &self.metadata {
                        out.insert("metadata".into(), value.clone());
                    }
                }
                Member::ThreadId => {
                    if let Some(value) = &self.thread_id {
                        out.insert("thread_id".into(), value.clone());
                    }
                }
                Member::Extra(name, value) => {
                    out.insert(name.clone(), value.clone());
                }
            }
        }
        out
    }

    pub fn to_exported_object(&self, issue_id: &str) -> Object {
        let mut dep = self.to_object();
        dep.insert("issue_id".into(), Value::from(issue_id));
        if self.created_at.is_none() {
            dep.insert("created_at".into(), Value::Null);
        }
        if self.created_by.is_none() {
            dep.insert("created_by".into(), Value::Null);
        }
        if self.metadata.is_none() {
            dep.insert("metadata".into(), Value::from("{}"));
        }
        if self.thread_id.is_none() {
            dep.insert("thread_id".into(), Value::from(""));
        }
        dep
    }
}

impl From<&Dangling> for Value {
    fn from(dangling: &Dangling) -> Value {
        Value::from(dangling.to_object())
    }
}

impl From<Dangling> for Value {
    fn from(dangling: Dangling) -> Value {
        Value::from(dangling.to_object())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json::{Format, parse, write};

    #[test]
    fn dangling_parses_valid_entries_defaults_falsy_types_and_preserves_export_order() {
        for bad in [
            "[]",
            "{}",
            r#"{"depends_on_id":""}"#,
            r#"{"depends_on_id":7}"#,
            r#"{"depends_on_id":"ex-1","type":true}"#,
        ] {
            let value = parse(bad.as_bytes()).unwrap().value;
            assert!(!Dangling::valid_value(&value), "{bad}");
            assert!(Dangling::from_value(value).is_none(), "{bad}");
        }
        for (raw_kind, expected_export) in [
            (
                r#"{"depends_on_id":"ex-1"}"#,
                r#"{"depends_on_id":"ex-1","issue_id":"ex-self","created_at":null,"created_by":null,"metadata":"{}","thread_id":""}"#,
            ),
            (
                r#"{"depends_on_id":"ex-1","type":null}"#,
                r#"{"depends_on_id":"ex-1","type":null,"issue_id":"ex-self","created_at":null,"created_by":null,"metadata":"{}","thread_id":""}"#,
            ),
            (
                r#"{"depends_on_id":"ex-1","type":""}"#,
                r#"{"depends_on_id":"ex-1","type":"","issue_id":"ex-self","created_at":null,"created_by":null,"metadata":"{}","thread_id":""}"#,
            ),
        ] {
            let dep = Dangling::from_value(parse(raw_kind.as_bytes()).unwrap().value).unwrap();
            assert_eq!(dep.depends_on_id(), "ex-1");
            assert_eq!(dep.kind(), BLOCKS, "{raw_kind}");
            assert_eq!(
                write(&Value::from(&dep), Format::COMPACT).unwrap(),
                raw_kind
            );
            let exported = Value::from(dep.to_exported_object("ex-self"));
            assert_eq!(
                write(&exported, Format::COMPACT).unwrap(),
                expected_export,
                "{raw_kind}"
            );
        }
        let raw =
            r#"{"depends_on_id":"ex-2","type":"tracks","note":"extra","metadata":"{\"a\":1}"}"#;
        let dep = Dangling::from_value(parse(raw.as_bytes()).unwrap().value).unwrap();
        assert_eq!(dep.kind(), "tracks");
        assert_eq!(write(&Value::from(&dep), Format::COMPACT).unwrap(), raw);
        let exported = Value::from(dep.to_exported_object("ex-self"));
        assert_eq!(
            write(&exported, Format::COMPACT).unwrap(),
            r#"{"depends_on_id":"ex-2","type":"tracks","note":"extra","metadata":"{\"a\":1}","issue_id":"ex-self","created_at":null,"created_by":null,"thread_id":""}"#
        );
    }
}
