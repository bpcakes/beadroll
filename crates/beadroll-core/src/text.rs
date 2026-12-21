mod number;
mod printable;

pub use number::{is_ascii_digits, parse_ascii_integer, parse_float, parse_integer};

use std::fmt::Write as _;

use crate::json::{Value, float_repr};

macro_rules! unrecognized_text {
    ($name:ident, $parse:path) => {
        impl $name {
            pub fn new(text: &str) -> Option<Self> {
                $parse(text).is_none().then(|| Self(text.into()))
            }

            fn from_string(text: String) -> Option<Self> {
                $parse(&text).is_none().then(|| Self(text.into_boxed_str()))
            }

            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl std::ops::Deref for $name {
            type Target = str;

            fn deref(&self) -> &str {
                self.as_str()
            }
        }

        impl AsRef<str> for $name {
            fn as_ref(&self) -> &str {
                self.as_str()
            }
        }

        impl std::borrow::Borrow<str> for $name {
            fn borrow(&self) -> &str {
                self.as_str()
            }
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(self.as_str())
            }
        }
    };
}

pub(crate) use unrecognized_text;

pub fn is_terminal_control(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
        )
}

pub(crate) fn is_printable(c: char) -> bool {
    let code = u32::from(c);
    printable::NON_PRINTABLE
        .binary_search_by(|&(start, end)| {
            if end < code {
                std::cmp::Ordering::Less
            } else if start > code {
                std::cmp::Ordering::Greater
            } else {
                std::cmp::Ordering::Equal
            }
        })
        .is_err()
}

pub fn repr_str(text: &str) -> String {
    repr_units(text.chars().map(Ok))
}

fn surrogateescaped(data: &[u8]) -> impl Iterator<Item = Result<char, u8>> + Clone {
    data.utf8_chunks().flat_map(|chunk| {
        chunk
            .valid()
            .chars()
            .map(Ok)
            .chain(chunk.invalid().iter().copied().map(Err))
    })
}

pub fn repr_bytes(data: &[u8]) -> String {
    repr_units(surrogateescaped(data))
}

pub fn printed_text(data: &[u8]) -> String {
    surrogateescaped(data)
        .map(|unit| unit.unwrap_or('?'))
        .collect()
}

fn json_chars(data: &[u8]) -> impl Iterator<Item = char> {
    surrogateescaped(data).map(|unit| unit.unwrap_or('\u{fffd}'))
}

pub fn json_text_bytes(data: &[u8]) -> String {
    json_chars(data).collect()
}

pub fn json_ascii_bytes(data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len() + 2);
    crate::json::write_chars(&mut out, json_chars(data), crate::json::Format::ASCII);
    out
}

fn repr_units(units: impl Iterator<Item = Result<char, u8>> + Clone) -> String {
    let has = |wanted: char| units.clone().any(|unit| unit == Ok(wanted));
    let quote = if has('\'') && !has('"') { '"' } else { '\'' };
    let mut out = String::new();
    out.push(quote);
    for unit in units {
        let c = match unit {
            Ok(c) => c,
            Err(byte) => {
                let _ = write!(out, "\\u{:04x}", 0xDC00 | u32::from(byte));
                continue;
            }
        };
        let code = u32::from(c);
        match c {
            _ if c == quote || c == '\\' => {
                out.push('\\');
                out.push(c);
            }
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            _ if code < 0x20 || code == 0x7F => {
                let _ = write!(out, "\\x{code:02x}");
            }
            _ if code < 0x7F || is_printable(c) => out.push(c),
            _ if code <= 0xFF => {
                let _ = write!(out, "\\x{code:02x}");
            }
            _ if code <= 0xFFFF => {
                let _ = write!(out, "\\u{code:04x}");
            }
            _ => {
                let _ = write!(out, "\\U{code:08x}");
            }
        }
    }
    out.push(quote);
    out
}

pub fn repr(value: &Value) -> String {
    let mut out = String::new();
    write_repr(&mut out, value);
    out
}

fn write_repr(out: &mut String, value: &Value) {
    match value {
        Value::Null => out.push_str("None"),
        Value::Bool(true) => out.push_str("True"),
        Value::Bool(false) => out.push_str("False"),
        Value::Int(int) => {
            let _ = write!(out, "{int}");
        }
        Value::Float(float) => {
            out.push_str(&float_repr(*float).unwrap_or_else(|_| "nan".to_owned()))
        }
        Value::Str(text) => out.push_str(&repr_str(text)),
        Value::Array(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push_str(", ");
                }
                write_repr(out, item);
            }
            out.push(']');
        }
        Value::Object(members) => {
            out.push('{');
            for (index, (key, item)) in members.iter().enumerate() {
                if index > 0 {
                    out.push_str(", ");
                }
                out.push_str(&repr_str(key));
                out.push_str(": ");
                write_repr(out, item);
            }
            out.push('}');
        }
    }
}

pub fn str_of(value: &Value) -> String {
    match value {
        Value::Str(text) => text.clone(),
        other => repr(other),
    }
}

pub fn is_space(c: char) -> bool {
    c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
}

pub fn strip(text: &str) -> &str {
    text.trim_matches(is_space)
}

pub fn is_lower_hex(text: &[u8]) -> bool {
    text.iter()
        .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

pub fn newlines(data: &[u8]) -> usize {
    data.iter().filter(|b| **b == b'\n').count()
}

pub fn strip_bytes(data: &[u8]) -> &[u8] {
    let space = |b: &u8| matches!(b, b' ' | b'\t' | b'\n' | b'\r' | 0x0B | 0x0C);
    let start = data.iter().position(|b| !space(b)).unwrap_or(data.len());
    let end = data
        .iter()
        .rposition(|b| !space(b))
        .map_or(start, |at| at + 1);
    data.get(start..end).unwrap_or_default()
}

pub fn shell_quote(text: &str) -> String {
    if text.is_empty() {
        return "''".to_owned();
    }
    let safe = |c: char| c.is_ascii_alphanumeric() || "_@%+=:,./-".contains(c);
    if text.chars().all(safe) {
        return text.to_owned();
    }
    format!("'{}'", text.replace('\'', "'\"'\"'"))
}

pub(crate) fn b36(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let mut number: Vec<u8> = bytes.iter().copied().skip_while(|b| *b == 0).collect();
    let mut out = String::new();
    while !number.is_empty() {
        let mut remainder = 0u32;
        for byte in &mut number {
            let current = (remainder << 8) | u32::from(*byte);
            *byte = (current / 36) as u8;
            remainder = current % 36;
        }
        out.push(char::from(
            DIGITS.get(remainder as usize).copied().unwrap_or(b'0'),
        ));
        let leading = number.iter().take_while(|b| **b == 0).count();
        number.drain(..leading);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json::parse;

    #[test]
    fn repr_quotes_strings_and_escapes_non_printable_characters() {
        assert_eq!(repr_str("a'b"), "\"a'b\"");
        assert_eq!(repr_str("a\"b"), "'a\"b'");
        assert_eq!(repr_str("a'\"b"), "'a\\'\"b'");
        let text = "\u{7f}\u{0}\u{200b}\u{a0}\u{378}é😀\u{e0001}\\\t\n\r";
        assert_eq!(
            repr_str(text),
            "'\\x7f\\x00\\u200b\\xa0\\u0378é😀\\U000e0001\\\\\\t\\n\\r'"
        );
        assert!(is_printable(' ') && is_printable('é') && !is_printable('\u{2028}'));
    }

    #[test]
    fn bytes_that_are_not_utf8_read_as_surrogateescape_makes_them() {
        assert_eq!(repr_bytes(b"a\xe2\x82b'"), "\"a\\udce2\\udc82b'\"");
        assert_eq!(printed_text(b"a\xffb\xe2\x82"), "a?b??");
        assert_eq!(
            json_ascii_bytes(b"\"\\\n\x7f\xc3\xa9\xf0\x9f\x98\x80\xff\x08\x0c\x01"),
            r#""\"\\\n\u007f\u00e9\ud83d\ude00\ufffd\b\f\u0001""#
        );
    }

    #[test]
    fn repr_and_str_of_json_values() {
        let value = parse(br#"[null, true, 1.0, {"k": "v"}, 18446744073709551615, 1e22]"#)
            .unwrap()
            .value;
        assert_eq!(
            repr(&value),
            "[None, True, 1.0, {'k': 'v'}, 18446744073709551615, 1e+22]"
        );
        assert_eq!(str_of(&Value::from("ex")), "ex");
        assert_eq!(str_of(&Value::Null), "None");
    }

    #[test]
    fn strips_use_unicode_whitespace_for_text_and_ascii_for_bytes() {
        assert_eq!(strip("\u{1c}\u{a0} x \u{3000}"), "x");
        assert_eq!(strip_bytes(b"\x0b\x0c x\t\n"), b"x");
        assert_eq!(strip_bytes(b" \xa0 "), b"\xa0");
        assert_eq!(strip_bytes(b"  "), b"");
    }

    #[test]
    fn shell_quote_preserves_each_argument_as_one_word() {
        assert_eq!(shell_quote("git@host:o/r.git"), "git@host:o/r.git");
        assert_eq!(shell_quote(""), "''");
        assert_eq!(shell_quote("a b"), "'a b'");
        assert_eq!(shell_quote("it's"), "'it'\"'\"'s'");
        assert_eq!(shell_quote("é"), "'é'");
    }

    #[test]
    fn b36_encodes_bytes_with_least_significant_digit_first() {
        assert_eq!(b36(&[0x00, 0xff, 0x10]), "sde1");
        assert_eq!(b36(&[]), "");
        assert_eq!(b36(&[0]), "");
        assert_eq!(b36(&[35]), "z");
        assert_eq!(b36(&[36]), "01");
    }

    #[test]
    fn lower_hex_is_digits_and_a_to_f_alone() {
        assert!(is_lower_hex(b"0123456789abcdef"));
        assert!(is_lower_hex(b""));
        assert!(!is_lower_hex(b"0A"));
        assert!(!is_lower_hex(b"g"));
        assert!(!is_lower_hex(b"0-1"));
    }
}
