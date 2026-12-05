use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStrExt as _;

use beadroll_core::code::Code;
use beadroll_core::text::{repr_bytes, str_of};
use beadroll_git::without_password;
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
        let part = |key: &str| renamed.get(key).map(str_of).unwrap_or_default();
        lines.push(format!(
            "  renamed {} -> {} (created on machine {})",
            part("from"),
            part("to"),
            part("replica")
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
    Ok(Outcome::new(synced.to_value(), lines))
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

fn shown_remote(raw: &OsStr) -> String {
    let (clean, dropped_authority) = without_password(raw);
    let (shown, dropped_query) = strip_url_query(clean.as_bytes());
    if dropped_authority || dropped_query {
        format!("{} (credentials omitted)", repr_bytes(shown))
    } else {
        repr_bytes(shown)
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
