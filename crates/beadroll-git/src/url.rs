use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::path::Path;

use crate::path::{exists, realpath};
use crate::text::is_space;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Redaction {
    Clean,
    Omitted,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SafeRemote {
    pub bytes: Vec<u8>,
    pub redaction: Redaction,
}

pub fn safe_display_remote(raw: &OsStr) -> Option<SafeRemote> {
    let bytes = raw.as_bytes();
    if bytes != strip_text_bytes(bytes) {
        return None;
    }
    let (clean, dropped_authority) = without_password(raw);
    let (shown, dropped_query) = without_query(clean.as_bytes());
    if has_unparsed_credentials(shown) {
        return None;
    }
    let redaction = if dropped_authority || dropped_query {
        Redaction::Omitted
    } else {
        Redaction::Clean
    };
    Some(SafeRemote {
        bytes: shown.to_vec(),
        redaction,
    })
}

pub fn display_remote_text(raw: &OsStr) -> String {
    match safe_display_remote(raw) {
        Some(safe) => String::from_utf8_lossy(&safe.bytes).into_owned(),
        None => "<remote>".to_owned(),
    }
}

pub fn redact_urls_in_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut start = 0;
    for (idx, ch) in text.char_indices() {
        if is_url_delimiter(ch) {
            if start < idx {
                push_redacted_token(&mut out, &text[start..idx]);
            }
            out.push(ch);
            start = idx + ch.len_utf8();
        }
    }
    if start < text.len() {
        push_redacted_token(&mut out, &text[start..]);
    }
    out
}

fn is_url_delimiter(ch: char) -> bool {
    ch.is_whitespace() || matches!(ch, '\'' | '"' | '`' | '<' | '>' | '(' | ')' | ',' | ';')
}

fn push_redacted_token(out: &mut String, token: &str) {
    let (rest, colon) = match token.strip_suffix(':') {
        Some(stripped) => (stripped, ":"),
        None => (token, ""),
    };
    let (prefix, rest) = match rest.strip_prefix('[') {
        Some(stripped) => ("[", stripped),
        None => ("", rest),
    };
    let open = rest.bytes().filter(|b| *b == b'[').count();
    let close = rest.bytes().filter(|b| *b == b']').count();
    let (core, close_bracket) = if close > open
        && let Some(stripped) = rest.strip_suffix(']')
    {
        (stripped, "]")
    } else {
        (rest, "")
    };
    let looks_like_remote = core.contains("://")
        || single_slash_scheme(core.as_bytes()).is_some()
        || core.find('@').is_some_and(|at| {
            let (before, after) = (&core[..at], &core[at + 1..]);
            before.contains(':') && !before.contains('/') && after.contains(':')
        });
    if !looks_like_remote {
        out.push_str(token);
        return;
    }
    match safe_display_remote(OsStr::new(core)) {
        Some(safe) if safe.redaction == Redaction::Omitted => {
            out.push_str(prefix);
            out.push_str(&String::from_utf8_lossy(&safe.bytes));
            out.push_str(close_bracket);
            out.push_str(colon);
        }
        Some(_) => out.push_str(token),
        None => {
            out.push_str(prefix);
            out.push_str("<remote>");
            out.push_str(close_bracket);
            out.push_str(colon);
        }
    }
}

fn scheme_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'.' | b'-')
}

fn single_slash_scheme(bytes: &[u8]) -> Option<(&[u8], &[u8])> {
    let colon = bytes.iter().position(|b| *b == b':')?;
    let scheme = &bytes[..colon];
    let rest = bytes[colon + 1..].strip_prefix(b"/")?;
    (!scheme.is_empty() && scheme.iter().copied().all(scheme_byte)).then_some((scheme, rest))
}

fn authority_has_credentials(scheme: &[u8], rest: &[u8]) -> bool {
    let end = rest.iter().position(|b| *b == b'/').unwrap_or(rest.len());
    let authority = &rest[..end];
    authority
        .iter()
        .rposition(|b| *b == b'@')
        .is_some_and(|at| {
            scheme.eq_ignore_ascii_case(b"http")
                || scheme.eq_ignore_ascii_case(b"https")
                || authority[..at].contains(&b':')
        })
}

fn has_unparsed_credentials(bytes: &[u8]) -> bool {
    if let Some((prefix_end, scheme)) = scheme_prefix(bytes) {
        if authority_has_credentials(scheme, &bytes[prefix_end..]) {
            return true;
        }
    } else {
        if bytes.windows(3).any(|w| w == b"://") && bytes.contains(&b'@') {
            return true;
        }
        if has_scp_or_malformed_credentials(bytes) {
            return true;
        }
        if !is_local_path(OsStr::from_bytes(bytes)) && bytes.contains(&b'?') {
            return true;
        }
    }
    bytes
        .iter()
        .position(|b| *b == b'?')
        .is_some_and(|query| bytes[query + 1..].contains(&b'='))
}

fn has_scp_or_malformed_credentials(bytes: &[u8]) -> bool {
    if bytes.starts_with(b"/") {
        return false;
    }
    if let Some((scheme, rest)) = single_slash_scheme(bytes)
        && authority_has_credentials(scheme, rest)
    {
        return true;
    }
    let head_end = bytes.iter().position(|b| *b == b'/').unwrap_or(bytes.len());
    let head = &bytes[..head_end];
    head.iter()
        .position(|b| *b == b'@')
        .is_some_and(|at| head[..at].contains(&b':'))
}

fn without_query(bytes: &[u8]) -> (&[u8], bool) {
    let Some(scheme_end) = bytes.windows(3).position(|w| w == b"://") else {
        return (bytes, false);
    };
    let after_scheme = scheme_end + 3;
    if bytes[..scheme_end].eq_ignore_ascii_case(b"file") && bytes[after_scheme..].starts_with(b"/")
    {
        return (bytes, false);
    }
    let Some(cut) = bytes[after_scheme..]
        .iter()
        .position(|b| matches!(b, b'?' | b'#'))
    else {
        return (bytes, false);
    };
    (&bytes[..after_scheme + cut], true)
}

pub fn without_password(url: &OsStr) -> (OsString, bool) {
    let bytes = url.as_bytes();
    let unchanged = || (url.to_owned(), false);
    let Some((prefix_end, scheme)) = scheme_prefix(bytes) else {
        return unchanged();
    };
    let (prefix, rest) = bytes.split_at(prefix_end);
    let end = rest
        .iter()
        .position(|b| matches!(b, b'/' | b'?' | b'#'))
        .unwrap_or(rest.len());
    let (head, after) = rest.split_at(end);
    let (authority, tail): (&[u8], Vec<u8>) = if let Some(at) = rposition(head, b'@') {
        let (authority, host) = (&head[..at], &head[at + 1..]);
        (authority, [host, after].concat())
    } else if after.contains(&b'@') && !host_and_port(head) {
        let at = rest.iter().position(|b| *b == b'@').unwrap_or_default();
        (&rest[..at], rest[at + 1..].to_vec())
    } else {
        return unchanged();
    };
    let scheme = scheme.to_ascii_lowercase();
    if scheme == b"http" || scheme == b"https" {
        return (OsString::from_vec([prefix, &tail].concat()), true);
    }
    if let Some(colon) = authority.iter().position(|b| *b == b':') {
        let user = &authority[..colon];
        let kept = if user.is_empty() {
            [prefix, &tail].concat()
        } else {
            [prefix, user, b"@", &tail].concat()
        };
        return (OsString::from_vec(kept), true);
    }
    unchanged()
}

fn scheme_word(bytes: &[u8]) -> Option<(&[u8], &[u8])> {
    if !bytes.first()?.is_ascii_alphabetic() {
        return None;
    }
    let end = bytes.iter().take_while(|b| scheme_byte(**b)).count();
    Some(bytes.split_at(end))
}

fn scheme_prefix(bytes: &[u8]) -> Option<(usize, &[u8])> {
    let (word, tail) = scheme_word(bytes)?;
    let (scheme, tail) = match tail.strip_prefix(b"::") {
        Some(inner) => scheme_word(inner)?,
        None => (word, tail),
    };
    let rest = tail.strip_prefix(b"://")?;
    Some((bytes.len() - rest.len(), scheme))
}

fn host_and_port(text: &[u8]) -> bool {
    let port = |rest: &[u8]| {
        rest.is_empty() || (rest.first() == Some(&b':') && rest[1..].iter().all(u8::is_ascii_digit))
    };
    if text.first() == Some(&b'[')
        && let Some(close) = text.iter().position(|b| *b == b']')
        && port(&text[close + 1..])
    {
        return true;
    }
    match text.iter().position(|b| *b == b':') {
        None => true,
        Some(colon) => port(&text[colon..]),
    }
}

fn rposition(bytes: &[u8], wanted: u8) -> Option<usize> {
    bytes.iter().rposition(|b| *b == wanted)
}

pub fn normalize_remote(url: &OsStr, cwd: &Path) -> OsString {
    let u = strip_text_bytes(url.as_bytes());
    let u = match u.strip_prefix(b"file://") {
        Some(path) if path.starts_with(b"/") => path,
        _ => u,
    };
    if u.starts_with(b"/") || exists(OsStr::from_bytes(u), cwd) {
        let real = realpath(OsStr::from_bytes(u), cwd);
        return OsString::from_vec(lowercase_text_bytes(&without_dot_git(
            real.as_os_str().as_bytes(),
        )));
    }
    let mut u = scheme_word(u)
        .and_then(|(_, tail)| tail.strip_prefix(b"://"))
        .unwrap_or(u);
    if let Some(at) = u.iter().position(|b| matches!(b, b'@' | b'/'))
        && at > 0
        && u[at] == b'@'
    {
        u = &u[at + 1..];
    }
    let mut u = u.to_vec();
    if let Some(colon) = u.iter().position(|b| matches!(b, b'/' | b':'))
        && colon > 0
        && u[colon] == b':'
        && u.get(colon + 1)
            .is_some_and(|b| *b != b'/' && !b.is_ascii_digit())
    {
        u[colon] = b'/';
    }
    let mut out = without_dot_git(&u);
    while out.last() == Some(&b'/') {
        out.pop();
    }
    OsString::from_vec(lowercase_text_bytes(&out))
}

fn without_dot_git(text: &[u8]) -> Vec<u8> {
    let (body, newline) = match text.strip_suffix(b"\n") {
        Some(body) => (body, &b"\n"[..]),
        None => (text, &b""[..]),
    };
    let body = body
        .strip_suffix(b".git/")
        .or_else(|| body.strip_suffix(b".git"))
        .unwrap_or(body);
    [body, newline].concat()
}

pub fn is_local_path(url: &OsStr) -> bool {
    let bytes = url.as_bytes();
    if bytes.first().is_some_and(u8::is_ascii_alphabetic) {
        let end = 1 + bytes[1..]
            .iter()
            .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'.' | b'-'))
            .count();
        if bytes[end..].starts_with(b"://") || bytes[end..].starts_with(b"::") {
            return false;
        }
    }
    let colon = bytes.iter().position(|b| *b == b':');
    let slash = bytes.iter().position(|b| *b == b'/');
    match (colon, slash) {
        (None, _) => true,
        (Some(colon), Some(slash)) => slash < colon,
        (Some(_), None) => false,
    }
}

pub fn strip_text_bytes(bytes: &[u8]) -> &[u8] {
    let mut chunks = bytes.utf8_chunks();
    let Some(first) = chunks.next() else {
        return bytes;
    };
    let leading = first.valid();
    let start = leading.len() - leading.trim_start_matches(is_space).len();
    let last = chunks.last().unwrap_or(first);
    let end = if last.invalid().is_empty() {
        let trailing = last.valid();
        bytes.len() - (trailing.len() - trailing.trim_end_matches(is_space).len())
    } else {
        bytes.len()
    };
    &bytes[start..end.max(start)]
}

fn lowercase_text_bytes(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    for chunk in bytes.utf8_chunks() {
        out.extend_from_slice(chunk.valid().to_lowercase().as_bytes());
        out.extend_from_slice(chunk.invalid());
    }
    out
}

#[cfg(test)]
mod tests;
