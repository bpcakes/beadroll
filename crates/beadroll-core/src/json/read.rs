use std::fmt;

use serde::de::{Deserialize, Deserializer, MapAccess, SeqAccess, Visitor};

use super::{Int, Object, Value};

pub const MAX_DEPTH: usize = 127;

#[derive(Clone, Debug, PartialEq)]
pub struct Parsed {
    pub value: Value,
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct ParseError(String);

pub fn parse(bytes: &[u8]) -> Result<Parsed, ParseError> {
    deserialize(bytes).map(|value| Parsed { value })
}

pub fn parse_strict(bytes: &[u8]) -> Result<Parsed, ParseError> {
    deserialize::<StrictValue>(bytes).map(|StrictValue(value)| Parsed { value })
}

pub(crate) fn deserialize<'a, T: Deserialize<'a>>(bytes: &'a [u8]) -> Result<T, ParseError> {
    serde_json::from_slice(bytes).map_err(|error| ParseError(error.to_string()))
}

impl<'de> Deserialize<'de> for Value {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Value, D::Error> {
        deserializer.deserialize_any(ValueVisitor)
    }
}

struct ValueVisitor;

impl<'de> Visitor<'de> for ValueVisitor {
    type Value = Value;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a JSON value")
    }

    fn visit_bool<E>(self, flag: bool) -> Result<Value, E> {
        Ok(Value::Bool(flag))
    }

    fn visit_i64<E>(self, value: i64) -> Result<Value, E> {
        Ok(Value::Int(Int::from(value)))
    }

    fn visit_u64<E>(self, value: u64) -> Result<Value, E> {
        Ok(Value::Int(Int::from_u64(value)))
    }

    fn visit_f64<E: serde::de::Error>(self, value: f64) -> Result<Value, E> {
        if value.is_finite() {
            Ok(Value::Float(value))
        } else {
            Err(E::custom("a number beyond a float"))
        }
    }

    fn visit_str<E>(self, text: &str) -> Result<Value, E> {
        Ok(Value::Str(text.to_owned()))
    }

    fn visit_string<E>(self, text: String) -> Result<Value, E> {
        Ok(Value::Str(text))
    }

    fn visit_unit<E>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut items: A) -> Result<Value, A::Error> {
        let mut out = Vec::with_capacity(items.size_hint().unwrap_or(0));
        while let Some(item) = items.next_element()? {
            out.push(item);
        }
        Ok(Value::Array(out))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut members: A) -> Result<Value, A::Error> {
        let mut out = Object::with_capacity(members.size_hint().unwrap_or(0));
        while let Some((key, value)) = members.next_entry::<String, Value>()? {
            out.insert(key, value);
        }
        Ok(Value::Object(Box::new(out)))
    }
}

struct StrictValue(Value);

impl<'de> Deserialize<'de> for StrictValue {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<StrictValue, D::Error> {
        deserializer
            .deserialize_any(StrictValueVisitor)
            .map(StrictValue)
    }
}

struct StrictValueVisitor;

impl<'de> Visitor<'de> for StrictValueVisitor {
    type Value = Value;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a JSON value without duplicate object keys")
    }

    fn visit_bool<E>(self, flag: bool) -> Result<Value, E> {
        Ok(Value::Bool(flag))
    }

    fn visit_i64<E>(self, value: i64) -> Result<Value, E> {
        Ok(Value::Int(Int::from(value)))
    }

    fn visit_u64<E>(self, value: u64) -> Result<Value, E> {
        Ok(Value::Int(Int::from_u64(value)))
    }

    fn visit_f64<E: serde::de::Error>(self, value: f64) -> Result<Value, E> {
        if value.is_finite() {
            Ok(Value::Float(value))
        } else {
            Err(E::custom("a number beyond a float"))
        }
    }

    fn visit_str<E>(self, text: &str) -> Result<Value, E> {
        Ok(Value::Str(text.to_owned()))
    }

    fn visit_string<E>(self, text: String) -> Result<Value, E> {
        Ok(Value::Str(text))
    }

    fn visit_unit<E>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut items: A) -> Result<Value, A::Error> {
        let mut out = Vec::with_capacity(items.size_hint().unwrap_or(0));
        while let Some(StrictValue(item)) = items.next_element()? {
            out.push(item);
        }
        Ok(Value::Array(out))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut members: A) -> Result<Value, A::Error> {
        let mut out = Object::with_capacity(members.size_hint().unwrap_or(0));
        while let Some((key, StrictValue(value))) = members.next_entry::<String, StrictValue>()? {
            if out.contains_key(&key) {
                return Err(serde::de::Error::custom(format!("duplicate key `{key}`")));
            }
            out.insert(key, value);
        }
        Ok(Value::Object(Box::new(out)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json::{Format, write};

    fn message(text: &[u8]) -> String {
        parse(text).map_or_else(|error| error.to_string(), |_| "parsed".to_owned())
    }

    fn compact(text: &[u8]) -> String {
        write(&parse(text).unwrap().value, Format::COMPACT).unwrap()
    }

    #[test]
    fn objects_keep_the_order_written_and_a_repeated_key_its_first_place_and_last_value() {
        assert_eq!(
            compact(b"{\"b\":1,\"a\":2,\"c\":3}"),
            "{\"b\":1,\"a\":2,\"c\":3}"
        );
        assert_eq!(compact(b"{\"a\":1,\"b\":2,\"a\":3}"), "{\"a\":3,\"b\":2}");
        assert_eq!(
            compact(b" [ 1 , {} , [] , null , true ] \n"),
            "[1,{},[],null,true]"
        );
    }

    #[test]
    fn integers_are_exact_within_a_u64_and_floats_beyond_them() {
        assert_eq!(parse(b"-0").unwrap().value, Value::Float(-0.0));
        assert_eq!(parse(b"0").unwrap().value, Value::from(0));
        assert_eq!(
            parse(b"-9223372036854775808").unwrap().value,
            Value::from(i64::MIN)
        );
        assert_eq!(compact(b"[18446744073709551615]"), "[18446744073709551615]");
        assert_eq!(
            parse(b"18446744073709551616").unwrap().value,
            Value::Float(18_446_744_073_709_551_616.0)
        );
        assert_eq!(
            parse(b"-9223372036854775809").unwrap().value,
            Value::Float(-9_223_372_036_854_775_809.0)
        );
        assert_eq!(
            compact(b"[1.0, 1e-05, 1E+16, 0.1]"),
            "[1.0,1e-05,1e+16,0.1]"
        );
    }

    #[test]
    fn numbers_json_has_no_room_for_are_refused() {
        for text in ["NaN", "[Infinity]", "[-Infinity]", "1e400", "[-1e400]"] {
            assert_ne!(message(text.as_bytes()), "parsed", "{text}");
        }
        assert_eq!(message(b"1e400"), "number out of range at line 1 column 5");
        assert_eq!(parse(b"1e-400").unwrap().value, Value::Float(0.0));
    }

    #[test]
    fn nesting_stops_at_the_ceiling_and_strings_hold_any_bracket() {
        let deep = |n: usize| format!("{}{}", "[".repeat(n), "]".repeat(n));
        assert!(parse(deep(MAX_DEPTH).as_bytes()).is_ok());
        assert_eq!(
            message(deep(MAX_DEPTH + 1).as_bytes()),
            "recursion limit exceeded at line 1 column 128"
        );
        let objects = |n: usize| format!("{}1{}", "{\"a\":".repeat(n), "}".repeat(n));
        assert!(parse(objects(MAX_DEPTH).as_bytes()).is_ok());
        assert!(parse(objects(MAX_DEPTH + 1).as_bytes()).is_err());
        assert!(parse(format!("[\"{}\"]", "[{".repeat(600)).as_bytes()).is_ok());
    }

    #[test]
    fn texts_are_utf8_without_surrogates_and_one_document_each() {
        assert_eq!(
            message(b"\"\xff\""),
            "invalid unicode code point at line 1 column 2"
        );
        assert_eq!(
            message(b"\"a\\ud800b\""),
            "unexpected end of hex escape at line 1 column 9"
        );
        assert_eq!(
            message(b"\"\\udc00\""),
            "lone leading surrogate in hex escape at line 1 column 7"
        );
        assert_eq!(
            message(b"\"a\xed\xa0\x80b\""),
            "invalid unicode code point at line 1 column 3"
        );
        assert_eq!(
            parse(b"\"\\ud83d\\ude00\"").unwrap().value,
            Value::from("\u{1f600}")
        );
        assert_eq!(
            message(b"\xef\xbb\xbf[]"),
            "expected value at line 1 column 1"
        );
        assert_eq!(
            message(b"\"a\tb\""),
            "control character (\\u0000-\\u001F) found while parsing a string at line 1 column 3"
        );
        assert_eq!(message(b"[] x"), "trailing characters at line 1 column 4");
        assert_eq!(message(b""), "EOF while parsing a value at line 1 column 0");
        assert_eq!(message(b"[1,]"), "trailing comma at line 1 column 4");
        assert_eq!(message(b"\n\n  ]"), "expected value at line 3 column 3");
    }

    #[test]
    fn parse_strict_rejects_duplicate_keys_at_any_depth() {
        assert!(parse_strict(b"{\"a\":1,\"b\":[{\"c\":2}]}").is_ok());
        assert!(parse_strict(b"{\"a\":1,\"a\":2}").is_err());
        assert!(parse_strict(b"{\"a\":{\"x\":1,\"x\":2}}").is_err());
        assert!(parse_strict(b"[{\"k\":1,\"k\":2}]").is_err());
    }
}
