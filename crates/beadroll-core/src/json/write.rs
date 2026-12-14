mod rows;

use std::borrow::Borrow;
use std::fmt::Write as _;

pub use rows::SpacedRows;

use super::Value;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Style {
    Compact,
    Spaced,
    Indented,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Format {
    pub style: Style,
    pub ascii: bool,
    pub sorted: bool,
}

impl Format {
    pub const COMPACT: Format = Format {
        style: Style::Compact,
        ascii: false,
        sorted: false,
    };
    pub const SPACED: Format = Format {
        style: Style::Spaced,
        ascii: false,
        sorted: false,
    };
    pub const ASCII: Format = Format {
        style: Style::Spaced,
        ascii: true,
        sorted: false,
    };
    pub const INDENTED: Format = Format {
        style: Style::Indented,
        ascii: true,
        sorted: false,
    };
    pub const CANONICAL: Format = Format {
        style: Style::Compact,
        ascii: false,
        sorted: true,
    };
    pub const SORTED_ASCII: Format = Format {
        style: Style::Spaced,
        ascii: true,
        sorted: true,
    };
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum WriteError {
    #[error("Out of range float values are not JSON compliant: {0}")]
    NotFinite(&'static str),
    #[error("nested deeper than any reader takes back")]
    TooDeep,
}

const WRITE_DEPTH: usize = 2 * super::MAX_DEPTH;

pub fn write(value: &Value, format: Format) -> Result<String, WriteError> {
    encode(value, format, &|_, _| Ok(()))
}

pub fn write_lines(
    values: impl IntoIterator<Item = impl Borrow<Value>>,
) -> Result<String, WriteError> {
    let mut out = String::new();
    for value in values {
        write_value::<WriteError>(&mut out, value.borrow(), Format::COMPACT, 0, &|_, _| Ok(()))?;
        out.push('\n');
    }
    Ok(out)
}

pub(crate) fn record_line(value: &Value) -> Option<String> {
    struct Inexact;
    impl From<WriteError> for Inexact {
        fn from(_: WriteError) -> Self {
            Self
        }
    }
    encode(value, Format::COMPACT, &|value, level| {
        let exact = match value {
            Value::Object(_) | Value::Array(_) => level < super::MAX_DEPTH,
            Value::Int(i) => (i128::from(i64::MIN)..=i128::from(u64::MAX)).contains(&i.as_i128()),
            _ => true,
        };
        exact.then_some(()).ok_or(Inexact)
    })
    .ok()
}

fn encode<E: From<WriteError>>(
    value: &Value,
    format: Format,
    check: &impl Fn(&Value, usize) -> Result<(), E>,
) -> Result<String, E> {
    let mut out = String::new();
    write_value(&mut out, value, format, 0, check)?;
    Ok(out)
}

fn write_value<E: From<WriteError>>(
    out: &mut String,
    value: &Value,
    format: Format,
    level: usize,
    check: &impl Fn(&Value, usize) -> Result<(), E>,
) -> Result<(), E> {
    if level > WRITE_DEPTH {
        return Err(WriteError::TooDeep.into());
    }
    check(value, level)?;
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(true) => out.push_str("true"),
        Value::Bool(false) => out.push_str("false"),
        Value::Int(int) => {
            let _ = write!(out, "{int}");
        }
        Value::Float(float) => out.push_str(&float_repr(*float)?),
        Value::Str(text) => write_str(out, text, format),
        Value::Array(items) => {
            if items.is_empty() {
                out.push_str("[]");
                return Ok(());
            }
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                separate(out, format.style, index, level + 1);
                write_value(out, item, format, level + 1, check)?;
            }
            close(out, format.style, level, ']');
        }
        Value::Object(members) => {
            if members.is_empty() {
                out.push_str("{}");
                return Ok(());
            }
            out.push('{');
            let mut member = |index, key: &str, item: &Value| {
                separate(out, format.style, index, level + 1);
                write_str(out, key, format);
                out.push_str(if format.style == Style::Compact {
                    ":"
                } else {
                    ": "
                });
                write_value(out, item, format, level + 1, check)
            };
            if format.sorted {
                let mut entries: Vec<_> = members.iter().collect();
                entries.sort_by(|a, b| a.0.cmp(b.0));
                for (index, (key, item)) in entries.into_iter().enumerate() {
                    member(index, key, item)?;
                }
            } else {
                for (index, (key, item)) in members.iter().enumerate() {
                    member(index, key, item)?;
                }
            }
            close(out, format.style, level, '}');
        }
    }
    Ok(())
}

fn separate(out: &mut String, style: Style, index: usize, level: usize) {
    match style {
        Style::Compact if index > 0 => out.push(','),
        Style::Spaced if index > 0 => out.push_str(", "),
        Style::Indented => {
            if index > 0 {
                out.push(',');
            }
            out.push('\n');
            out.extend(std::iter::repeat_n(' ', level));
        }
        _ => {}
    }
}

fn close(out: &mut String, style: Style, level: usize, bracket: char) {
    if style == Style::Indented {
        out.push('\n');
        out.extend(std::iter::repeat_n(' ', level));
    }
    out.push(bracket);
}

fn needs_escape(c: char, format: Format) -> bool {
    matches!(c, '\0'..='\u{1f}' | '"' | '\\') || (format.ascii && c > '~')
}

pub(crate) fn write_str(out: &mut String, mut text: &str, format: Format) {
    out.push('"');
    while let Some(at) = text
        .bytes()
        .position(|b| needs_escape(char::from(b), format))
    {
        // A match is ASCII or the first byte of a non-ASCII character in ASCII output.
        let (plain, rest) = text.split_at(at);
        out.push_str(plain);
        let mut chars = rest.chars();
        if let Some(c) = chars.next() {
            escape(out, c);
        }
        text = chars.as_str();
    }
    out.push_str(text);
    out.push('"');
}

pub(crate) fn write_chars(out: &mut String, chars: impl Iterator<Item = char>, format: Format) {
    out.push('"');
    for c in chars {
        if needs_escape(c, format) {
            escape(out, c);
        } else {
            out.push(c);
        }
    }
    out.push('"');
}

fn escape(out: &mut String, c: char) {
    match c {
        '"' => out.push_str("\\\""),
        '\\' => out.push_str("\\\\"),
        '\n' => out.push_str("\\n"),
        '\r' => out.push_str("\\r"),
        '\t' => out.push_str("\\t"),
        '\u{8}' => out.push_str("\\b"),
        '\u{c}' => out.push_str("\\f"),
        _ => {
            let mut units = [0u16; 2];
            for unit in c.encode_utf16(&mut units) {
                let _ = write!(out, "\\u{unit:04x}");
            }
        }
    }
}

pub fn float_repr(value: f64) -> Result<String, WriteError> {
    if value.is_nan() {
        return Err(WriteError::NotFinite("nan"));
    }
    if value.is_infinite() {
        return Err(WriteError::NotFinite(if value > 0.0 {
            "inf"
        } else {
            "-inf"
        }));
    }
    if value == 0.0 {
        return Ok(if value.is_sign_negative() {
            "-0.0"
        } else {
            "0.0"
        }
        .to_owned());
    }
    let (digits, exponent) = shortest_digits(value.abs());
    let mut out = String::new();
    if value.is_sign_negative() {
        out.push('-');
    }
    if (-4..16).contains(&exponent) {
        if exponent >= 0 {
            let point = exponent.unsigned_abs() as usize + 1;
            if digits.len() <= point {
                out.push_str(&digits);
                out.extend(std::iter::repeat_n('0', point - digits.len()));
                out.push_str(".0");
            } else {
                let (whole, fraction) = digits.split_at(point);
                let _ = write!(out, "{whole}.{fraction}");
            }
        } else {
            out.push_str("0.");
            out.extend(std::iter::repeat_n(
                '0',
                exponent.unsigned_abs() as usize - 1,
            ));
            out.push_str(&digits);
        }
    } else {
        let (first, rest) = digits.split_at(1.min(digits.len()));
        out.push_str(first);
        if !rest.is_empty() {
            out.push('.');
            out.push_str(rest);
        }
        let _ = write!(
            out,
            "e{}{:02}",
            if exponent < 0 { '-' } else { '+' },
            exponent.unsigned_abs()
        );
    }
    Ok(out)
}

fn shortest_digits(value: f64) -> (String, i32) {
    let split = |text: &str| -> (String, i32) {
        let (mantissa, exponent) = text.split_once('e').unwrap_or((text, "0"));
        (
            mantissa.chars().filter(char::is_ascii_digit).collect(),
            exponent.parse().unwrap_or(0),
        )
    };
    let shortest = format!("{value:e}");
    let (digits, exponent) = split(&shortest);
    let even = format!("{:.*e}", digits.len() - 1, value);
    if even != shortest && even.parse::<f64>() == Ok(value) {
        split(&even)
    } else {
        (digits, exponent)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json::{Int, Object, parse};

    fn written(text: &str, format: Format) -> String {
        write(&parse(text.as_bytes()).unwrap().value, format).unwrap()
    }

    #[test]
    fn a_float_halfway_between_two_shortest_forms_takes_the_even_one() {
        for (text, repr) in [
            ("-1993134990826411.25", "-1993134990826411.2"),
            ("1234567890123456.75", "1234567890123456.8"),
            ("123456789012345.625", "123456789012345.62"),
            ("4503599627370497.5", "4503599627370498.0"),
        ] {
            assert_eq!(float_repr(text.parse().unwrap()).unwrap(), repr, "{text}");
        }
    }

    #[test]
    fn the_shortest_float_at_an_exponent_boundary_reads_back_exactly() {
        let exact = 2.0_f64.powi(-24);
        assert_eq!(float_repr(exact).unwrap(), "5.960464477539063e-08");
        for exponent in 1_u64..2047 {
            let power = exponent << 52;
            for bits in [power - 1, power, power + 1] {
                let value = f64::from_bits(bits);
                for signed in [value, -value] {
                    let text = float_repr(signed).unwrap();
                    let Value::Float(read) = parse(text.as_bytes()).unwrap().value else {
                        panic!("float {text}");
                    };
                    assert_eq!(read.to_bits(), signed.to_bits(), "{text}");
                }
            }
        }
    }

    #[test]
    fn floats_keep_shortest_roundtrip_digits_and_exponent_spelling() {
        for (value, repr) in [
            (1e16, "1e+16"),
            (1e15, "1000000000000000.0"),
            (1e-5, "1e-05"),
            (1e-4, "0.0001"),
            (0.1, "0.1"),
            (-0.0, "-0.0"),
            (5e-324, "5e-324"),
            (1.797_693_134_862_315_7e308, "1.7976931348623157e+308"),
            (123_456_789_012_345_680.0, "1.2345678901234568e+17"),
            (1.5e300, "1.5e+300"),
            (100.0, "100.0"),
            (1e22, "1e+22"),
            (0.300_000_000_000_000_04, "0.30000000000000004"),
            (-2.5, "-2.5"),
            (123.456, "123.456"),
        ] {
            assert_eq!(float_repr(value).unwrap(), repr, "{value:e}");
        }
        assert_eq!(float_repr(f64::NAN), Err(WriteError::NotFinite("nan")));
        assert_eq!(
            float_repr(f64::NEG_INFINITY),
            Err(WriteError::NotFinite("-inf"))
        );
    }

    #[test]
    fn copied_string_runs_escape_exactly_like_individual_characters() {
        let controls: String = (0_u8..=127).map(char::from).collect();
        for text in [
            "",
            "plain",
            "é漢😀",
            "\n\r\t\"\\",
            "\0é\\漢\n😀\"",
            "é😀\u{7f}\u{2028}\u{2029}",
            &controls,
        ] {
            for format in [
                Format::COMPACT,
                Format::SPACED,
                Format::CANONICAL,
                Format::ASCII,
            ] {
                let mut expected = String::from("prefix");
                write_chars(&mut expected, text.chars(), format);
                let mut actual = String::from("prefix");
                write_str(&mut actual, text, format);
                assert_eq!(actual, expected);
            }
        }
    }

    #[test]
    fn strings_escape_controls_and_follow_the_selected_unicode_mode() {
        let text = "\u{7f}\u{0}\u{2028}é😀\"\\/\u{8}\u{c}\n\r\t";
        let mut ascii = String::new();
        write_str(&mut ascii, text, Format::ASCII);
        assert_eq!(
            ascii,
            r#""\u007f\u0000\u2028\u00e9\ud83d\ude00\"\\/\b\f\n\r\t""#
        );
        let mut raw = String::new();
        write_str(&mut raw, text, Format::COMPACT);
        assert_eq!(raw, "\"\u{7f}\\u0000\u{2028}é😀\\\"\\\\/\\b\\f\\n\\r\\t\"");
    }

    #[test]
    fn every_dialect_lays_out_as_json_dumps() {
        let text = r#"{"b": 1, "a": [1, {}, []], "c": {}}"#;
        assert_eq!(
            written(text, Format::COMPACT),
            r#"{"b":1,"a":[1,{},[]],"c":{}}"#
        );
        assert_eq!(
            written(text, Format::SPACED),
            r#"{"b": 1, "a": [1, {}, []], "c": {}}"#
        );
        assert_eq!(
            written(text, Format::CANONICAL),
            r#"{"a":[1,{},[]],"b":1,"c":{}}"#
        );
        assert_eq!(
            written(text, Format::SORTED_ASCII),
            r#"{"a": [1, {}, []], "b": 1, "c": {}}"#
        );
        assert_eq!(
            written(text, Format::INDENTED),
            "{\n \"b\": 1,\n \"a\": [\n  1,\n  {},\n  []\n ],\n \"c\": {}\n}"
        );
        assert_eq!(written("[]", Format::INDENTED), "[]");
    }

    #[test]
    fn values_built_in_memory_are_checked_before_they_are_written() {
        let mut members = Object::new();
        members.insert("x".into(), Value::Float(f64::INFINITY));
        assert_eq!(
            write(&Value::from(members), Format::COMPACT),
            Err(WriteError::NotFinite("inf"))
        );
        let widest = Int::from_i128(i128::MAX);
        assert_eq!(
            write(&Value::Int(widest), Format::COMPACT).as_deref(),
            Ok("170141183460469231731687303715884105727")
        );
        let mut deep = Value::Null;
        for _ in 0..=WRITE_DEPTH {
            deep = Value::Array(vec![deep]);
        }
        assert_eq!(write(&deep, Format::COMPACT), Err(WriteError::TooDeep));
    }
}
