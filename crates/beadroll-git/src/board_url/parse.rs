use std::ffi::OsStr;

use super::{EndpointError, reject};
use crate::url::{Redaction, is_local_path, safe_display_remote, strip_text_bytes};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ParsedBoardUrl {
    Network(String),
    FileUrl { decoded_path: String },
    Local(String),
}

impl ParsedBoardUrl {
    pub(super) fn is_local_or_file(&self) -> bool {
        matches!(self, Self::FileUrl { .. } | Self::Local(_))
    }
}

pub(super) fn has_control_char(text: &str) -> bool {
    text.chars()
        .any(|ch| ch.is_control() || matches!(ch, '\u{80}'..='\u{9f}'))
}

fn has_helper_prefix(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut bracket_depth = 0usize;
    let mut index = 0usize;
    while index < bytes.len() {
        match bytes[index] {
            b'/' if bracket_depth == 0 => return false,
            b'[' => bracket_depth += 1,
            b']' => bracket_depth = bracket_depth.saturating_sub(1),
            b':' if bracket_depth == 0 && bytes.get(index + 1) == Some(&b':') => return true,
            _ => {}
        }
        index += 1;
    }
    false
}

fn validate_host_port(host_port: &str, label: &str) -> Result<(), EndpointError> {
    if host_port.is_empty() || host_port.bytes().any(|b| b.is_ascii_whitespace()) {
        return Err(reject(format!("board remote {label} host is invalid")));
    }
    let (host, port) = if let Some(rest) = host_port.strip_prefix('[') {
        let Some(close) = rest.find(']') else {
            return Err(reject(format!("board remote {label} host is invalid")));
        };
        let inner = &rest[..close];
        if inner.is_empty() || inner.contains(['[', ']']) {
            return Err(reject(format!("board remote {label} host is invalid")));
        }
        let after = &rest[close + 1..];
        let port = if after.is_empty() {
            None
        } else if let Some(p) = after.strip_prefix(':') {
            Some(p)
        } else {
            return Err(reject(format!("board remote {label} port is invalid")));
        };
        (inner, port)
    } else if host_port.contains(['[', ']']) {
        return Err(reject(format!("board remote {label} host is invalid")));
    } else if let Some((h, p)) = host_port.split_once(':') {
        (h, Some(p))
    } else {
        (host_port, None)
    };
    if host.is_empty()
        || host.starts_with('-')
        || host.bytes().any(|b| b.is_ascii_whitespace())
        || host.contains(['/', '@', '%'])
    {
        return Err(reject(format!("board remote {label} host is invalid")));
    }
    if let Some(port) = port
        && (port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()))
    {
        return Err(reject(format!("board remote {label} port is invalid")));
    }
    Ok(())
}

fn validate_ssh_user(user: &str) -> Result<(), EndpointError> {
    if user.is_empty()
        || user.starts_with('-')
        || user.bytes().any(|b| b.is_ascii_whitespace())
        || user.contains([':', '/', '@', '%', '[', ']'])
    {
        return Err(reject("board remote SSH user is invalid"));
    }
    Ok(())
}

fn validate_scp_host(host: &str) -> Result<(), EndpointError> {
    if host.is_empty() || host.bytes().any(|b| b.is_ascii_whitespace()) {
        return Err(reject("board remote SSH host is invalid"));
    }
    if let Some(rest) = host.strip_prefix('[') {
        let Some(inner) = rest.strip_suffix(']') else {
            return Err(reject("board remote SSH host is invalid"));
        };
        if inner.is_empty()
            || inner.starts_with('-')
            || inner.contains(['[', ']', '/', '@', '%'])
            || inner.bytes().any(|b| b.is_ascii_whitespace())
        {
            return Err(reject("board remote SSH host is invalid"));
        }
        return Ok(());
    }
    if host.starts_with('-') || host.contains([':', '/', '[', ']', '@', '%']) {
        return Err(reject("board remote SSH host is invalid"));
    }
    Ok(())
}

fn split_scp(text: &str) -> Option<(&str, &str)> {
    let bytes = text.as_bytes();
    let mut in_brackets = false;
    for (idx, &b) in bytes.iter().enumerate() {
        match b {
            b'[' => in_brackets = true,
            b']' => in_brackets = false,
            b'/' if !in_brackets => return None,
            b':' if !in_brackets => return Some((&text[..idx], &text[idx + 1..])),
            _ => {}
        }
    }
    None
}

pub fn decode_file_url_path(raw: &str) -> Result<String, EndpointError> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut idx = 0;
    while idx < bytes.len() {
        if bytes[idx] == b'%' {
            let (Some(&hi), Some(&lo)) = (bytes.get(idx + 1), bytes.get(idx + 2)) else {
                return Err(reject("file:/// board remote has malformed percent escape"));
            };
            let (Some(hi), Some(lo)) = (hex_nibble(hi), hex_nibble(lo)) else {
                return Err(reject("file:/// board remote has malformed percent escape"));
            };
            let byte = (hi << 4) | lo;
            if byte <= 0x1f || byte == 0x7f {
                return Err(reject(
                    "file:/// board remote decodes to a control character",
                ));
            }
            out.push(byte);
            idx += 3;
        } else {
            out.push(bytes[idx]);
            idx += 1;
        }
    }
    let decoded = String::from_utf8(out)
        .map_err(|_| reject("file:/// board remote decodes to non-UTF-8 bytes"))?;
    if has_control_char(&decoded) {
        return Err(reject(
            "file:/// board remote decodes to a control character",
        ));
    }
    Ok(decoded)
}

pub fn encode_file_url_path(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for byte in path.bytes() {
        let safe = byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'-' | b'_' | b'.' | b'~');
        if safe {
            out.push(byte as char);
        } else {
            use std::fmt::Write as _;
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn parse_scheme_url(text: &str, scheme_end: usize) -> Result<ParsedBoardUrl, EndpointError> {
    let scheme = &text[..scheme_end];
    let rest = &text[scheme_end + 3..];
    // Git treats non-lowercase schemes (e.g. `SSH://`, `FILE:///`) as external remote helpers.
    match scheme {
        "https" | "http" => {
            if rest.contains(['?', '#']) {
                return Err(reject(
                    "board remote must not contain query or fragment components",
                ));
            }
            let authority = rest.split('/').next().unwrap_or_default();
            validate_host_port(authority, "HTTP")?;
            Ok(ParsedBoardUrl::Network(text.to_owned()))
        }
        "ssh" => {
            if rest.contains(['?', '#']) {
                return Err(reject(
                    "board remote must not contain query or fragment components",
                ));
            }
            let Some((authority, path)) = rest.split_once('/') else {
                return Err(reject("ssh:// board remote must include a repository path"));
            };
            if path.is_empty() {
                return Err(reject("ssh:// board remote must include a repository path"));
            }
            let host_port = if let Some((user, host_port)) = authority.rsplit_once('@') {
                validate_ssh_user(user)?;
                host_port
            } else {
                authority
            };
            validate_host_port(host_port, "SSH")?;
            Ok(ParsedBoardUrl::Network(text.to_owned()))
        }
        "git" => {
            if rest.contains(['?', '#']) {
                return Err(reject(
                    "board remote must not contain query or fragment components",
                ));
            }
            let Some((authority, path)) = rest.split_once('/') else {
                return Err(reject("git:// board remote must include a repository path"));
            };
            if path.is_empty() || authority.contains('@') {
                return Err(reject("git:// board remote authority or path is invalid"));
            }
            validate_host_port(authority, "git://")?;
            Ok(ParsedBoardUrl::Network(text.to_owned()))
        }
        "file" => {
            if !rest.starts_with('/') {
                return Err(reject(
                    "file:// board remotes must use an empty host (file:///...)",
                ));
            }
            let decoded_path = decode_file_url_path(rest)?;
            Ok(ParsedBoardUrl::FileUrl { decoded_path })
        }
        _ => Err(reject(
            "board remote scheme is not allowed (use lowercase https://, http://, ssh://, git://, file:///, SCP, or a local path)",
        )),
    }
}

pub fn parse_board_url(raw: &OsStr) -> Result<ParsedBoardUrl, EndpointError> {
    let text = raw
        .to_str()
        .ok_or_else(|| reject("board remote must be valid UTF-8"))?;
    if text.is_empty()
        || has_control_char(text)
        || text.as_bytes() != strip_text_bytes(text.as_bytes())
    {
        return Err(reject(
            "board remote must be a non-empty URL or path without control characters or surrounding whitespace",
        ));
    }
    match safe_display_remote(raw) {
        Some(safe) if safe.redaction == Redaction::Clean => {}
        _ => {
            return Err(reject(
                "board remote must not embed credentials or query parameters; use SSH, a Git credential helper, or GIT_CONFIG_*",
            ));
        }
    }
    if has_helper_prefix(text) {
        return Err(reject("board remote helpers (<helper>::) are not allowed"));
    }
    if let Some(scheme_end) = text.find("://")
        && !text[..scheme_end].contains('/')
    {
        return parse_scheme_url(text, scheme_end);
    }
    if is_local_path(raw) {
        return Ok(ParsedBoardUrl::Local(text.to_owned()));
    }
    let Some((user_host, path)) = split_scp(text) else {
        return Err(reject("board remote is not a supported URL or local path"));
    };
    if path.is_empty() || text.contains(['?', '#']) {
        return Err(reject("SCP board remote path is invalid"));
    }
    let host = if let Some((user, host)) = user_host.rsplit_once('@') {
        validate_ssh_user(user)?;
        host
    } else {
        user_host
    };
    validate_scp_host(host)?;
    Ok(ParsedBoardUrl::Network(text.to_owned()))
}
