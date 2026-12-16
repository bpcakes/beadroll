use std::fmt;

use serde::de::{Deserialize, Deserializer, MapAccess, SeqAccess, Visitor};

use super::borrowed::Borrowed;
use crate::id::EventId;
use crate::json::{Object, Value};

#[derive(Clone, Debug, PartialEq, Default)]
pub(crate) enum Text<T = String> {
    #[default]
    Absent,
    Null,
    Str(T),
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
                Member::Op => read.op = Text::of(value).into_string(),
                Member::Replica => read.replica = Text::of(value).into_string(),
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
    (scalars => $other:expr) => {
        other_kinds!(numbers_and_booleans => $other);

        fn visit_str<E: serde::de::Error>(self, _: &str) -> Result<Self::Value, E> {
            Ok($other)
        }

        fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
            Ok($other)
        }
    };
    (numbers_and_booleans => $other:expr) => {
        other_kinds!($other; visit_bool(bool), visit_i64(i64), visit_u64(u64), visit_f64(f64));
    };
    ($other:expr; $($method:ident($kind:ty)),+) => {
        $(
            fn $method<E: serde::de::Error>(self, _: $kind) -> Result<Self::Value, E> {
                Ok($other)
            }
        )+
    };
}

struct TextVisitor<T>(fn(&str) -> T);

impl<'de, T> Visitor<'de> for TextVisitor<T> {
    type Value = Text<T>;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("text, null or anything")
    }

    fn visit_str<E: serde::de::Error>(self, text: &str) -> Result<Text<T>, E> {
        Ok(Text::Str((self.0)(text)))
    }

    fn visit_unit<E: serde::de::Error>(self) -> Result<Text<T>, E> {
        Ok(Text::Null)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Text<T>, A::Error> {
        while seq.next_element::<Value>()?.is_some() {}
        Ok(Text::Other)
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Text<T>, A::Error> {
        while map.next_entry::<String, Value>()?.is_some() {}
        Ok(Text::Other)
    }

    other_kinds!(numbers_and_booleans => Text::Other);
}

impl<'de> Deserialize<'de> for Text {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Text, D::Error> {
        deserializer.deserialize_any(TextVisitor(str::to_owned))
    }
}

struct IdMember(Option<EventId>);

impl<'de> Deserialize<'de> for IdMember {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(Self(
            match deserializer.deserialize_any(TextVisitor(EventId::parse))? {
                Text::Str(id) => id,
                _ => None,
            },
        ))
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
                while let Some(IdMember(item)) = seq.next_element()? {
                    match item {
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

            other_kinds!(scalars => DepsMember(Vec::new(), false));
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
                        Member::Id => read.id = map.next_value::<IdMember>()?.0,
                        Member::Op => read.op = map.next_value::<Text>()?.into_string(),
                        Member::Replica => read.replica = map.next_value::<Text>()?.into_string(),
                        Member::Deps => {
                            let DepsMember(ids, valid) = map.next_value()?;
                            read.deps = ids;
                            read.deps_valid = valid;
                        }
                        Member::Data => read.data = map.next_value::<DataMember>()?.0,
                        Member::V => read.v = Some(map.next_value()?),
                        Member::Issue => read.issue = map.next_value()?,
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

            other_kinds!(scalars => Envelope::default());
        }

        deserializer.deserialize_any(EnvelopeVisitor)
    }
}

#[cfg(test)]
mod tests;
