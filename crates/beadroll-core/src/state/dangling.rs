use std::collections::HashMap;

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

#[derive(Clone, Debug)]
pub struct Dangling {
    pub(crate) depends_on_id: String,
    pub(crate) raw_type: RawType,
    pub(crate) created_at: Option<Value>,
    pub(crate) created_by: Option<Value>,
    pub(crate) metadata: Option<Value>,
    pub(crate) thread_id: Option<Value>,
    pub(crate) order: Vec<Member>,
}

const _: () = assert!(std::mem::size_of::<Option<Dangling>>() == std::mem::size_of::<Dangling>());

const EXTRA_SCAN: usize = 12;

fn extra_members(order: &[Member]) -> impl Iterator<Item = (&str, &Value)> {
    order.iter().filter_map(|member| match member {
        Member::Extra(name, value) => Some((name.as_str(), value)),
        Member::DependsOnId
        | Member::Type
        | Member::CreatedAt
        | Member::CreatedBy
        | Member::Metadata
        | Member::ThreadId => None,
    })
}

impl PartialEq for Dangling {
    fn eq(&self, other: &Self) -> bool {
        if self.depends_on_id != other.depends_on_id
            || self.raw_type != other.raw_type
            || self.created_at != other.created_at
            || self.created_by != other.created_by
            || self.metadata != other.metadata
            || self.thread_id != other.thread_id
            || self.order.len() != other.order.len()
        {
            return false;
        }
        if self.order.len() <= EXTRA_SCAN {
            extra_members(&self.order).all(|(name, value)| {
                extra_members(&other.order)
                    .any(|(other_name, other_value)| other_name == name && other_value == value)
            })
        } else {
            let other_extras: HashMap<&str, &Value> = extra_members(&other.order).collect();
            extra_members(&self.order).all(|(name, value)| other_extras.get(name) == Some(&value))
        }
    }
}

impl Dangling {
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

#[derive(Clone, Debug, Default)]
pub struct DanglingList {
    slots: Vec<Option<Dangling>>,
    live: usize,
}

impl DanglingList {
    pub const EMPTY: Self = Self {
        slots: Vec::new(),
        live: 0,
    };

    pub fn len(&self) -> usize {
        self.live
    }

    pub fn is_empty(&self) -> bool {
        self.live == 0
    }

    pub fn iter(&self) -> DanglingIter<'_> {
        DanglingIter {
            slots: self.slots.iter(),
            remaining: self.live,
        }
    }

    pub(crate) fn push(&mut self, dep: Dangling) {
        self.slots.push(Some(dep));
        self.live += 1;
    }

    pub(crate) fn take_all(&mut self) -> impl Iterator<Item = Dangling> + use<> {
        self.live = 0;
        std::mem::take(&mut self.slots).into_iter().flatten()
    }

    pub(super) fn slot(&self, at: usize) -> Option<&Dangling> {
        self.slots.get(at)?.as_ref()
    }

    pub(super) fn take_slot(&mut self, at: usize) -> Option<Dangling> {
        let dep = self.slots.get_mut(at)?.take()?;
        self.live -= 1;
        Some(dep)
    }

    pub(super) fn slot_count(&self) -> usize {
        self.slots.len()
    }

    #[cfg(test)]
    pub(crate) fn has_holes(&self) -> bool {
        self.live != self.slots.len()
    }

    pub(super) fn compact(&mut self) {
        self.slots.retain(Option::is_some);
    }
}

impl Default for &DanglingList {
    fn default() -> Self {
        static EMPTY: DanglingList = DanglingList::EMPTY;
        &EMPTY
    }
}

impl From<Vec<Dangling>> for DanglingList {
    fn from(entries: Vec<Dangling>) -> Self {
        let live = entries.len();
        let slots = entries.into_iter().map(Some).collect();
        Self { slots, live }
    }
}

impl PartialEq for DanglingList {
    fn eq(&self, other: &Self) -> bool {
        self.live == other.live && self.iter().eq(other.iter())
    }
}

impl<'a> IntoIterator for &'a DanglingList {
    type Item = &'a Dangling;
    type IntoIter = DanglingIter<'a>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

pub struct DanglingIter<'a> {
    slots: std::slice::Iter<'a, Option<Dangling>>,
    remaining: usize,
}

impl<'a> Iterator for DanglingIter<'a> {
    type Item = &'a Dangling;

    fn next(&mut self) -> Option<&'a Dangling> {
        let dep = self.slots.by_ref().find_map(Option::as_ref)?;
        self.remaining -= 1;
        Some(dep)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.remaining, Some(self.remaining))
    }
}

impl ExactSizeIterator for DanglingIter<'_> {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json::{Format, parse, write};

    fn parse_dangling(raw: &str) -> Dangling {
        Dangling::from_value(parse(raw.as_bytes()).unwrap().value).unwrap()
    }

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
            let dep = parse_dangling(raw_kind);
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
        let dep = parse_dangling(raw);
        assert_eq!(dep.kind(), "tracks");
        assert_eq!(write(&Value::from(&dep), Format::COMPACT).unwrap(), raw);
        let exported = Value::from(dep.to_exported_object("ex-self"));
        assert_eq!(
            write(&exported, Format::COMPACT).unwrap(),
            r#"{"depends_on_id":"ex-2","type":"tracks","note":"extra","metadata":"{\"a\":1}","issue_id":"ex-self","created_at":null,"created_by":null,"thread_id":""}"#
        );
    }

    #[test]
    fn dangling_equality_is_order_independent_and_list_skips_mid_batch_holes() {
        let first =
            parse_dangling(r#"{"depends_on_id":"ex-1","type":"tracks","note":1,"extra":2}"#);
        let reordered =
            parse_dangling(r#"{"extra":2,"type":"tracks","note":1,"depends_on_id":"ex-1"}"#);
        let different =
            parse_dangling(r#"{"extra":3,"type":"tracks","note":1,"depends_on_id":"ex-1"}"#);
        assert_eq!(first, reordered);
        assert_ne!(first, different);

        let mut forward = String::from(r#"{"depends_on_id":"ex-many""#);
        let mut backward = String::from("{");
        for index in 0..20 {
            forward.push_str(&format!(r#","ext_{index}":{index}"#));
        }
        forward.push('}');
        for index in (0..20).rev() {
            backward.push_str(&format!(r#""ext_{index}":{index},"#));
        }
        backward.push_str(r#""depends_on_id":"ex-many"}"#);
        assert_eq!(parse_dangling(&forward), parse_dangling(&backward));

        let mut list = DanglingList::from(vec![
            parse_dangling(r#"{"depends_on_id":"ex-a"}"#),
            parse_dangling(r#"{"depends_on_id":"ex-b"}"#),
            parse_dangling(r#"{"depends_on_id":"ex-c"}"#),
        ]);
        assert!(!list.has_holes());
        assert_eq!(list.take_slot(1).unwrap().depends_on_id(), "ex-b");
        assert_eq!(list.take_slot(1), None);
        assert!(list.has_holes());
        assert_eq!(list.len(), 2);
        assert_eq!(list.iter().len(), 2);
        let remaining: Vec<&str> = list.iter().map(Dangling::depends_on_id).collect();
        assert_eq!(remaining, ["ex-a", "ex-c"]);
        let settled = DanglingList::from(vec![
            parse_dangling(r#"{"depends_on_id":"ex-a"}"#),
            parse_dangling(r#"{"depends_on_id":"ex-c"}"#),
        ]);
        assert_eq!(list, settled);
        list.compact();
        assert!(!list.has_holes());
        assert_eq!(list.slot_count(), 2);
    }
}
