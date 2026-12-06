use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStrExt as _;

use beadroll_core::code::Code;
use beadroll_core::text::repr_bytes;
use beadroll_git::{remote_digest, strip_text_bytes, without_password, without_query};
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
        if expected.remote.is_some() {
            return Err(Failure::new(
                Code::ExpectationMismatch,
                "the tracker has no coordination remote, not what --expect-remote named: nothing \
                 was exchanged",
            ));
        }
        return Err(Failure::new(
            Code::NoRemote,
            "no coordination remote known for this tracker: pass --remote",
        ));
    };
    expect_remote(&remote.url, expected.remote)?;
    expect_ref(&ctx.ws.ref_name()?, expected.ref_name)?;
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

fn expect_remote(actual: &OsStr, expected: Option<&OsStr>) -> Result<(), Failure> {
    let Some(expected) = expected else {
        return Ok(());
    };
    let expected_bytes = expected.as_bytes();
    let matched = if is_remote_id(expected_bytes) {
        expected_bytes == remote_digest(actual).as_bytes()
    } else {
        expected_bytes == actual.as_bytes()
    };
    if matched {
        return Ok(());
    }
    let message = match shown_actual_remote(actual) {
        Some(shown) => format!(
            "the coordination remote is {shown}, not what --expect-remote named: nothing was \
             exchanged"
        ),
        None => "the coordination remote does not match --expect-remote: nothing was exchanged"
            .to_owned(),
    };
    Err(Failure::new(Code::ExpectationMismatch, message))
}

fn is_remote_id(bytes: &[u8]) -> bool {
    bytes.strip_prefix(b"sha256:").is_some_and(|hex| {
        hex.len() == 64 && hex.iter().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    })
}

fn expect_ref(actual: &str, expected: Option<&OsStr>) -> Result<(), Failure> {
    let Some(expected) = expected else {
        return Ok(());
    };
    if expected.as_bytes() == actual.as_bytes() {
        return Ok(());
    }
    Err(Failure::new(
        Code::ExpectationMismatch,
        format!(
            "the coordination ref is {}, not the expected {}: nothing was exchanged",
            repr_bytes(actual.as_bytes()),
            repr_bytes(expected.as_bytes()),
        ),
    ))
}

fn shown_actual_remote(raw: &OsStr) -> Option<String> {
    let bytes = raw.as_bytes();
    if bytes != strip_text_bytes(bytes) {
        return None;
    }
    let (clean, dropped_authority) = without_password(raw);
    let (shown, dropped_query) = without_query(clean.as_bytes());
    if has_unparsed_credentials(shown) {
        return None;
    }
    Some(if dropped_authority || dropped_query {
        format!("{} (credentials omitted)", repr_bytes(shown))
    } else {
        repr_bytes(shown)
    })
}

fn has_unparsed_credentials(bytes: &[u8]) -> bool {
    if let Some(scheme_end) = bytes.windows(3).position(|w| w == b"://") {
        let prefix = &bytes[..scheme_end];
        let rest = &bytes[scheme_end + 3..];
        let authority_end = rest.iter().position(|b| *b == b'/').unwrap_or(rest.len());
        let authority = &rest[..authority_end];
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
    } else if !bytes.starts_with(b"/")
        && let Some(at) = bytes.iter().rposition(|b| *b == b'@')
        && bytes[..at].contains(&b':')
    {
        return true;
    }
    bytes
        .iter()
        .position(|b| *b == b'?')
        .is_some_and(|query| bytes[query + 1..].contains(&b'='))
}
