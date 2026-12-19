use super::super::manifest::BOARD_FORMAT;
use crate::json::{self, Value};

pub(super) enum EnvelopeVersion {
    V2,
    Other(String),
}

pub(super) fn parse_envelope_version(
    value: Option<&Value>,
    raw_line: &[u8],
) -> Option<EnvelopeVersion> {
    match value {
        Some(Value::Int(version)) => Some(if version.as_i64() == Some(BOARD_FORMAT) {
            EnvelopeVersion::V2
        } else {
            EnvelopeVersion::Other(version.to_string())
        }),
        Some(Value::Float(_)) => {
            let token = extract_top_level_v_token(raw_line)?;
            let is_integer = !token.bytes().any(|b| matches!(b, b'.' | b'e' | b'E'));
            is_integer.then(|| EnvelopeVersion::Other(token.to_owned()))
        }
        _ => None,
    }
}

fn extract_top_level_v_token(raw: &[u8]) -> Option<&str> {
    let mut pos = skip_json_ws(raw, 0);
    if raw.get(pos) != Some(&b'{') {
        return None;
    }
    pos = skip_json_ws(raw, pos + 1);
    while pos < raw.len() && raw[pos] != b'}' {
        let key_end = skip_json_string(raw, pos)?;
        let key: String = json::deserialize(&raw[pos..key_end]).ok()?;
        pos = skip_json_ws(raw, key_end);
        if raw.get(pos) != Some(&b':') {
            return None;
        }
        pos = skip_json_ws(raw, pos + 1);
        let val_end = skip_json_value(raw, pos)?;
        if key == "v" {
            return std::str::from_utf8(&raw[pos..val_end]).ok();
        }
        pos = skip_json_ws(raw, val_end);
        if raw.get(pos) == Some(&b',') {
            pos = skip_json_ws(raw, pos + 1);
        }
    }
    None
}

fn skip_json_ws(raw: &[u8], mut pos: usize) -> usize {
    while raw
        .get(pos)
        .is_some_and(|b| matches!(b, b' ' | b'\t' | b'\r' | b'\n'))
    {
        pos += 1;
    }
    pos
}

fn skip_json_string(raw: &[u8], start: usize) -> Option<usize> {
    if raw.get(start) != Some(&b'"') {
        return None;
    }
    let mut pos = start + 1;
    while let Some(&b) = raw.get(pos) {
        if b == b'\\' {
            pos = pos.checked_add(2)?;
        } else if b == b'"' {
            return Some(pos + 1);
        } else {
            pos += 1;
        }
    }
    None
}

fn skip_json_value(raw: &[u8], start: usize) -> Option<usize> {
    match *raw.get(start)? {
        b'"' => skip_json_string(raw, start),
        b'{' | b'[' => {
            let mut depth = 0usize;
            let mut pos = start;
            while let Some(&b) = raw.get(pos) {
                match b {
                    b'"' => pos = skip_json_string(raw, pos)?,
                    b'{' | b'[' => {
                        depth += 1;
                        pos += 1;
                    }
                    b'}' | b']' => {
                        depth = depth.checked_sub(1)?;
                        pos += 1;
                        if depth == 0 {
                            return Some(pos);
                        }
                    }
                    _ => pos += 1,
                }
            }
            None
        }
        _ => {
            let mut pos = start;
            while raw
                .get(pos)
                .is_some_and(|b| !matches!(b, b' ' | b'\t' | b'\r' | b'\n' | b',' | b'}' | b']'))
            {
                pos += 1;
            }
            Some(pos)
        }
    }
}
