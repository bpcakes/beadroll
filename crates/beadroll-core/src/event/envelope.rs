use std::fmt;

use serde::de::{Deserialize, Deserializer, MapAccess, SeqAccess, Visitor};

use super::borrowed::Borrowed;
use crate::id::EventId;
use crate::json::{Object, Value};

#[derive(Clone, Debug, PartialEq, Default)]
pub(crate) enum Text {
    #[default]
    Absent,
    Null,
    Str(String),
    Other,
}

impl Text {
    pub(crate) fn as_str(&self) -> Option<&str> {
        match self {
            Text::Str(text) => Some(text),
            _ => None,
        }
    }

    pub(crate) fn into_string(self) -> Option<String> {
        match self {
            Self::Str(text) => Some(text),
            _ => None,
        }
    }

    fn of(value: Value) -> Text {
        match value {
            Value::Null => Text::Null,
            Value::Str(text) => Text::Str(text),
            _ => Text::Other,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Default)]
pub(crate) enum Data {
    #[default]
    Absent,
    Null,
    Object(Object),
    Other,
}

impl Data {
    pub(crate) fn as_object(&self) -> Option<&Object> {
        match self {
            Data::Object(data) => Some(data),
            _ => None,
        }
    }

    fn of(value: Value) -> Data {
        match value {
            Value::Null => Data::Null,
            Value::Object(data) => Data::Object(*data),
            _ => Data::Other,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Default)]
pub(crate) struct Envelope {
    pub(crate) object: bool,
    pub(crate) id: Option<EventId>,
    pub(crate) op: Option<String>,
    pub(crate) replica: Option<String>,
    pub(crate) deps: Vec<EventId>,
    pub(crate) deps_valid: bool,
    pub(crate) data: Data,
    pub(crate) v: Option<Value>,
    pub(crate) issue: Text,
    pub(crate) actor: Option<Value>,
    pub(crate) place: Option<Value>,
}

impl Envelope {
    fn empty() -> Envelope {
        Envelope {
            object: true,
            deps_valid: true,
            ..Envelope::default()
        }
    }

    pub(crate) fn from_value(value: Value) -> Envelope {
        let Value::Object(members) = value else {
            return Envelope::default();
        };
        let mut read = Envelope::empty();
        for (name, value) in *members {
            match Member::named(&name) {
                Member::Id => read.id = Text::of(value).as_str().and_then(EventId::parse),
                Member::Op => read.op = Text::of(value).as_str().map(str::to_owned),
                Member::Replica => read.replica = Text::of(value).as_str().map(str::to_owned),
                Member::Deps => {
                    read.deps.clear();
                    read.deps_valid = false;
                    if let Value::Array(items) = value {
                        read.deps_valid = true;
                        for item in &items {
                            match item.as_str().and_then(EventId::parse) {
                                Some(id) => read.deps.push(id),
                                None => read.deps_valid = false,
                            }
                        }
                    }
                }
                Member::Data => read.data = Data::of(value),
                Member::V => read.v = Some(value),
                Member::Issue => read.issue = Text::of(value),
                Member::Actor => read.actor = Some(value),
                Member::Where => read.place = Some(value),
                Member::Other => {}
            }
        }
        read
    }

    pub(crate) fn problem(&self) -> Option<String> {
        self.borrowed().checked_id().err()
    }

    pub(crate) fn attempt_id(&self) -> Result<EventId, String> {
        self.borrowed().attempt_id()
    }

    pub(crate) fn payload_problem(&self) -> Option<String> {
        self.borrowed().payload_problem()
    }

    fn borrowed(&self) -> Borrowed<'_> {
        Borrowed {
            object: self.object,
            id: self.id,
            op: self.op.as_deref(),
            replica: self.replica.as_deref(),
            deps_valid: self.deps_valid,
            data_valid: !matches!(self.data, Data::Other),
            data: self.data.as_object(),
            v: self.v.as_ref(),
            issue_valid: !matches!(self.issue, Text::Other),
            issue: self.issue.as_str(),
            actor: self.actor.as_ref(),
            place: self.place.as_ref(),
        }
    }
}

#[derive(Clone, Copy)]
enum Member {
    Id,
    Op,
    Replica,
    Deps,
    Data,
    V,
    Issue,
    Actor,
    Where,
    Other,
}

impl Member {
    fn named(name: &str) -> Member {
        match name {
            "id" => Member::Id,
            "op" => Member::Op,
            "replica" => Member::Replica,
            "deps" => Member::Deps,
            "data" => Member::Data,
            "v" => Member::V,
            "issue" => Member::Issue,
            "actor" => Member::Actor,
            "where" => Member::Where,
            _ => Member::Other,
        }
    }
}

impl<'de> Deserialize<'de> for Member {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Member, D::Error> {
        struct MemberVisitor;

        impl Visitor<'_> for MemberVisitor {
            type Value = Member;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a member name")
            }

            fn visit_str<E: serde::de::Error>(self, name: &str) -> Result<Member, E> {
                Ok(Member::named(name))
            }
        }

        deserializer.deserialize_str(MemberVisitor)
    }
}

macro_rules! other_kinds {
    ($other:expr) => {
        fn visit_bool<E: serde::de::Error>(self, _: bool) -> Result<Self::Value, E> {
            Ok($other)
        }

        fn visit_i64<E: serde::de::Error>(self, _: i64) -> Result<Self::Value, E> {
            Ok($other)
        }

        fn visit_u64<E: serde::de::Error>(self, _: u64) -> Result<Self::Value, E> {
            Ok($other)
        }

        fn visit_f64<E: serde::de::Error>(self, _: f64) -> Result<Self::Value, E> {
            Ok($other)
        }
    };
}

struct TextMember(Text);

impl<'de> Deserialize<'de> for TextMember {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<TextMember, D::Error> {
        struct TextVisitor;

        impl<'de> Visitor<'de> for TextVisitor {
            type Value = TextMember;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("text, null or anything")
            }

            fn visit_str<E: serde::de::Error>(self, text: &str) -> Result<TextMember, E> {
                Ok(TextMember(Text::Str(text.to_owned())))
            }

            fn visit_string<E: serde::de::Error>(self, text: String) -> Result<TextMember, E> {
                Ok(TextMember(Text::Str(text)))
            }

            fn visit_unit<E: serde::de::Error>(self) -> Result<TextMember, E> {
                Ok(TextMember(Text::Null))
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<TextMember, A::Error> {
                while seq.next_element::<Value>()?.is_some() {}
                Ok(TextMember(Text::Other))
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<TextMember, A::Error> {
                while map.next_entry::<String, Value>()?.is_some() {}
                Ok(TextMember(Text::Other))
            }

            other_kinds!(TextMember(Text::Other));
        }

        deserializer.deserialize_any(TextVisitor)
    }
}

struct DepsMember(Vec<EventId>, bool);

impl<'de> Deserialize<'de> for DepsMember {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<DepsMember, D::Error> {
        struct DepsVisitor;

        impl<'de> Visitor<'de> for DepsVisitor {
            type Value = DepsMember;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a list of event ids or anything")
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<DepsMember, A::Error> {
                let mut ids = Vec::with_capacity(seq.size_hint().unwrap_or(0));
                let mut valid = true;
                while let Some(TextMember(item)) = seq.next_element::<TextMember>()? {
                    match item.as_str().and_then(EventId::parse) {
                        Some(id) => ids.push(id),
                        None => valid = false,
                    }
                }
                Ok(DepsMember(ids, valid))
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<DepsMember, A::Error> {
                while map.next_entry::<String, Value>()?.is_some() {}
                Ok(DepsMember(Vec::new(), false))
            }

            fn visit_str<E: serde::de::Error>(self, _: &str) -> Result<DepsMember, E> {
                Ok(DepsMember(Vec::new(), false))
            }

            fn visit_unit<E: serde::de::Error>(self) -> Result<DepsMember, E> {
                Ok(DepsMember(Vec::new(), false))
            }

            other_kinds!(DepsMember(Vec::new(), false));
        }

        deserializer.deserialize_any(DepsVisitor)
    }
}

struct DataMember(Data);

impl<'de> Deserialize<'de> for DataMember {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<DataMember, D::Error> {
        Value::deserialize(deserializer).map(|value| DataMember(Data::of(value)))
    }
}

impl<'de> Deserialize<'de> for Envelope {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Envelope, D::Error> {
        struct EnvelopeVisitor;

        impl<'de> Visitor<'de> for EnvelopeVisitor {
            type Value = Envelope;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("an event")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Envelope, A::Error> {
                let mut read = Envelope::empty();
                while let Some(member) = map.next_key::<Member>()? {
                    match member {
                        Member::Id => {
                            let TextMember(text) = map.next_value()?;
                            read.id = text.as_str().and_then(EventId::parse);
                        }
                        Member::Op => {
                            let TextMember(text) = map.next_value()?;
                            read.op = text.as_str().map(str::to_owned);
                        }
                        Member::Replica => {
                            let TextMember(text) = map.next_value()?;
                            read.replica = text.as_str().map(str::to_owned);
                        }
                        Member::Deps => {
                            let DepsMember(ids, valid) = map.next_value()?;
                            read.deps = ids;
                            read.deps_valid = valid;
                        }
                        Member::Data => read.data = map.next_value::<DataMember>()?.0,
                        Member::V => read.v = Some(map.next_value()?),
                        Member::Issue => read.issue = map.next_value::<TextMember>()?.0,
                        Member::Actor => read.actor = Some(map.next_value()?),
                        Member::Where => read.place = Some(map.next_value()?),
                        Member::Other => {
                            map.next_value::<Value>()?;
                        }
                    }
                }
                Ok(read)
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Envelope, A::Error> {
                while seq.next_element::<Value>()?.is_some() {}
                Ok(Envelope::default())
            }

            fn visit_str<E: serde::de::Error>(self, _: &str) -> Result<Envelope, E> {
                Ok(Envelope::default())
            }

            fn visit_unit<E: serde::de::Error>(self) -> Result<Envelope, E> {
                Ok(Envelope::default())
            }

            other_kinds!(Envelope::default());
        }

        deserializer.deserialize_any(EnvelopeVisitor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json::{Format, MAX_DEPTH, parse, write};

    fn both_ways(text: &str) -> Envelope {
        let as_line: Envelope = serde_json::from_slice(text.as_bytes()).unwrap();
        let as_value = Envelope::from_value(parse(text.as_bytes()).unwrap().value);
        assert_eq!(as_line, as_value, "{text}");
        as_line
    }

    const ID: &str = "01a11621-e285-7398-ab1c-b9af4864eaa2";
    const OTHER: &str = "01a11621-e285-7398-ab1c-b9af4864eaa3";

    #[test]
    fn every_member_is_read_as_the_value_reads_it() {
        let text = format!(
            r#"{{"v": 1, "id": "{ID}", "replica": "a", "deps": ["{OTHER}"], "actor": {{"agent": "x"}}, "op": "set", "issue": "{ID}", "data": {{"fields": {{"title": "t"}}}}, "where": {{"branch": "main"}}, "extra": [1, {{}}]}}"#
        );
        let read = both_ways(&text);
        assert!(read.object);
        assert_eq!(read.id, EventId::parse(ID));
        assert_eq!(read.op.as_deref(), Some("set"));
        assert_eq!(read.replica.as_deref(), Some("a"));
        assert_eq!(read.deps, [EventId::parse(OTHER).unwrap()]);
        assert!(read.deps_valid);
        assert_eq!(read.v, Some(Value::from(1)));
        assert_eq!(read.issue, Text::Str(ID.to_owned()));
        assert_eq!(
            read.data.as_object().and_then(|d| d.get("fields")),
            parse(br#"{"title": "t"}"#).ok().map(|p| p.value).as_ref()
        );
        assert_eq!(
            read.actor,
            parse(br#"{"agent": "x"}"#).ok().map(|p| p.value)
        );
        assert_eq!(
            read.place,
            parse(br#"{"branch": "main"}"#).ok().map(|p| p.value)
        );
        assert_eq!(read.problem(), None);
        assert_eq!(read.payload_problem(), None);
    }

    #[test]
    fn members_of_other_kinds_are_noted_not_kept() {
        let read = both_ways(
            r#"{"id": 5, "op": null, "replica": [1, 2], "deps": {"a": [1]}, "data": "x", "issue": {"k": null}, "v": "1"}"#,
        );
        assert!(read.object);
        assert_eq!(read.id, None);
        assert_eq!(read.op, None);
        assert_eq!(read.replica, None);
        assert!(read.deps.is_empty() && !read.deps_valid);
        assert_eq!(read.data, Data::Other);
        assert_eq!(read.issue, Text::Other);
        assert_eq!(read.v, Some(Value::from("1")));
        let read = both_ways(r#"{"deps": [true, 1.5, null, "x"], "issue": null, "data": null}"#);
        assert!(!read.deps_valid);
        assert_eq!(read.issue, Text::Null);
        assert_eq!(read.data, Data::Null);
        assert_eq!(read.problem().as_deref(), Some("id is not a UUID"));
    }

    #[test]
    fn the_ids_among_the_deps_are_kept_when_another_item_is_not_one() {
        let read = both_ways(&format!(r#"{{"deps": ["{ID}", 7, "{OTHER}"]}}"#));
        assert_eq!(
            read.deps,
            [EventId::parse(ID).unwrap(), EventId::parse(OTHER).unwrap()]
        );
        assert!(!read.deps_valid);
    }

    #[test]
    fn a_line_that_is_no_object_is_no_event() {
        for text in [
            "[1, 2]",
            "\"x\"",
            "null",
            "true",
            "7",
            "-1.5",
            "18446744073709551615",
        ] {
            let read = both_ways(text);
            assert!(!read.object, "{text}");
            assert_eq!(
                read.problem().as_deref(),
                Some("event is not an object"),
                "{text}"
            );
        }
    }

    #[test]
    fn a_repeated_member_keeps_its_last_value() {
        let read = both_ways(&format!(
            r#"{{"id": "{ID}", "id": "x", "op": 1, "op": "set", "deps": [1], "deps": []}}"#
        ));
        assert_eq!(read.id, None);
        assert_eq!(read.op.as_deref(), Some("set"));
        assert!(read.deps.is_empty() && read.deps_valid);
    }

    #[test]
    fn an_envelope_read_from_a_value_is_the_one_read_from_its_line() {
        let texts = [
            format!(
                r#"{{"v": true, "id": "{ID}", "replica": "mé", "deps": [], "actor": null, "op": "claim", "issue": null, "data": {{"generation": 3, "mode": "offline", "x": [1, {{"y": 2.5}}]}}, "where": null, "where": {{"commit": "c"}}}}"#
            ),
            r#"{"v": 1.0, "data": {"a": {"b": {"c": [[[]]]}}, "a": 1}, "unknown": {"deep": [1, 2]}}"#
                .to_owned(),
            r#"{}"#.to_owned(),
        ];
        for text in texts {
            let read = both_ways(&text);
            let written = write(&parse(text.as_bytes()).unwrap().value, Format::COMPACT).unwrap();
            assert_eq!(both_ways(&written), read, "{text}");
        }
    }

    #[test]
    fn a_line_nested_too_deep_is_refused_wherever_the_nesting_is() {
        let nested = |depth: usize| format!("{}{}", "[".repeat(depth), "]".repeat(depth));
        let (deep, fine) = (nested(MAX_DEPTH), nested(MAX_DEPTH - 1));
        let lines = [
            format!(r#"{{"unknown": {deep}}}"#),
            format!(r#"{{"issue": {deep}}}"#),
            format!(r#"{{"deps": {{"a": {deep}}}}}"#),
            format!(r#"{{"data": {{"a": {deep}}}}}"#),
            format!(r#"{{"actor": {{"a": {deep}}}}}"#),
            deep.clone(),
            format!(r#"{{"unknown": {fine}}}"#),
            format!(r#"{{"issue": {fine}}}"#),
            format!(r#"{{"id": 1, "unknown": {fine}}}"#),
        ];
        for line in lines {
            let as_value = parse(line.as_bytes()).is_ok();
            let as_envelope = crate::json::deserialize::<Envelope>(line.as_bytes()).is_ok();
            assert_eq!(as_value, as_envelope, "{line}");
        }
        assert!(parse(format!(r#"{{"unknown": {deep}}}"#).as_bytes()).is_err());
        assert!(parse(format!(r#"{{"unknown": {fine}}}"#).as_bytes()).is_ok());
    }
}
