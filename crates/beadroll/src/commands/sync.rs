use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStrExt as _;

use beadroll_core::code::Code;
use beadroll_core::text::repr_bytes;
use beadroll_git::{strip_text_bytes, without_password};
use beadroll_sync::synchronise;

use super::{Context, Failure, Outcome};

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Expected<'a> {
    pub(crate) remote: Option<&'a OsStr>,
    pub(crate) ref_name: Option<&'a OsStr>,
}

pub(crate) fn sync(
    ctx: &Context<'_>,
    remote: Option<&OsString>,
    expected: &Expected<'_>,
) -> Result<Outcome, Failure> {
    let remote = ctx.ws.endpoint(remote.map(OsString::as_os_str))?;
    let Some(remote) = remote.filter(|remote| !remote.url.is_empty()) else {
        if let Some(expected_remote) = expected.remote {
            return Err(Failure::new(
                Code::ExpectationMismatch,
                format!(
                    "the tracker has no coordination remote, not the expected {}: nothing was \
                     exchanged",
                    shown_remote(expected_remote),
                ),
            ));
        }
        return Err(Failure::new(
            Code::NoRemote,
            "no coordination remote known for this tracker: pass --remote",
        ));
    };
    expect(Kind::Remote, &remote.url, expected.remote)?;
    expect(
        Kind::Ref,
        OsStr::new(&ctx.ws.ref_name()?),
        expected.ref_name,
    )?;
    let synced = synchronise(ctx.ws, &remote)?;
    let mut lines = vec![format!(
        "Synced with {}: pulled {}, pushed {} event(s)",
        remote.url.to_string_lossy(),
        synced.pulled,
        synced.pushed
    )];
    for renamed in &synced.renamed {
        lines.push(format!(
            "  renamed {} -> {} (created on machine {})",
            renamed.from, renamed.to, renamed.replica
        ));
    }
    for path in &synced.forked_journals {
        lines.push(format!(
            "  ! {path} differed from the published copy; ours was kept beside it and the \
             published copy used"
        ));
    }
    if synced.integrity > 0 {
        lines.push(format!(
            "  ! {} integrity problem(s); see `bead info`",
            synced.integrity
        ));
    }
    Ok(Outcome::new(synced, lines))
}

#[derive(Clone, Copy)]
enum Kind {
    Remote,
    Ref,
}

fn expect(kind: Kind, actual: &OsStr, expected: Option<&OsStr>) -> Result<(), Failure> {
    let Some(expected) = expected else {
        return Ok(());
    };
    if expected.as_bytes() == actual.as_bytes() {
        return Ok(());
    }
    let (what, actual_shown, expected_shown) = match kind {
        Kind::Remote => (
            "coordination remote",
            shown_remote(actual),
            shown_remote(expected),
        ),
        Kind::Ref => (
            "coordination ref",
            repr_bytes(actual.as_bytes()),
            repr_bytes(expected.as_bytes()),
        ),
    };
    Err(Failure::new(
        Code::ExpectationMismatch,
        format!(
            "the {what} is {actual_shown}, not the expected {expected_shown}: nothing was exchanged"
        ),
    ))
}

enum Redaction<'a> {
    Plain(&'a [u8]),
    Cleaned(Vec<u8>),
    Omitted,
}

fn shown_remote(raw: &OsStr) -> String {
    match redact_remote(raw) {
        Redaction::Plain(bytes) => repr_bytes(bytes),
        Redaction::Cleaned(bytes) => format!("{} (credentials omitted)", repr_bytes(&bytes)),
        Redaction::Omitted => "the given remote (redacted)".to_owned(),
    }
}

fn redact_remote(raw: &OsStr) -> Redaction<'_> {
    let raw_bytes = raw.as_bytes();
    let trimmed = strip_text_bytes(raw_bytes);
    let (without_auth, dropped_auth) = without_password(OsStr::from_bytes(trimmed));
    let (cleaned, dropped_query) = strip_url_query(without_auth.as_bytes());
    if looks_credential_bearing(cleaned) {
        return Redaction::Omitted;
    }
    if dropped_auth || dropped_query {
        return Redaction::Cleaned(cleaned.to_vec());
    }
    Redaction::Plain(raw_bytes)
}

fn looks_credential_bearing(bytes: &[u8]) -> bool {
    if let Some(scheme_end) = bytes.windows(3).position(|w| w == b"://") {
        let prefix = &bytes[..scheme_end];
        let rest = &bytes[scheme_end + 3..];
        let authority_end = rest.iter().position(|b| *b == b'/').unwrap_or(rest.len());
        let authority = &rest[..authority_end];
        if !valid_scheme_prefix(prefix) && rest.contains(&b'@') {
            return true;
        }
        if let Some(at) = authority.iter().rposition(|b| *b == b'@') {
            let scheme = prefix
                .windows(2)
                .position(|w| w == b"::")
                .map_or(prefix, |sep| &prefix[sep + 2..]);
            if scheme.eq_ignore_ascii_case(b"http")
                || scheme.eq_ignore_ascii_case(b"https")
                || authority[..at].contains(&b':')
            {
                return true;
            }
        }
    } else if let Some(at) = bytes.iter().position(|b| *b == b'@') {
        let before_at = &bytes[..at];
        if before_at.contains(&b':') && !before_at.contains(&b'/') {
            return true;
        }
    }
    bytes
        .iter()
        .position(|b| *b == b'?')
        .is_some_and(|query| bytes[query + 1..].contains(&b'='))
}

fn valid_scheme_prefix(prefix: &[u8]) -> bool {
    let is_word = |word: &[u8]| {
        word.first().is_some_and(u8::is_ascii_alphabetic)
            && word[1..]
                .iter()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'.' | b'-'))
    };
    match prefix.windows(2).position(|w| w == b"::") {
        Some(sep) => is_word(&prefix[..sep]) && is_word(&prefix[sep + 2..]),
        None => is_word(prefix),
    }
}

fn strip_url_query(bytes: &[u8]) -> (&[u8], bool) {
    let Some(scheme_end) = bytes.windows(3).position(|w| w == b"://") else {
        return (bytes, false);
    };
    let after_scheme = scheme_end + 3;
    let Some(cut) = bytes[after_scheme..]
        .iter()
        .position(|b| matches!(b, b'?' | b'#'))
    else {
        return (bytes, false);
    };
    (&bytes[..after_scheme + cut], true)
}
