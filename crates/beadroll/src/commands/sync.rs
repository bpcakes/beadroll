use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStrExt as _;

use beadroll_core::code::Code;
use beadroll_core::text::{printed_text, repr_str, str_of};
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
        return Err(Failure::new(
            Code::NoRemote,
            "no coordination remote known for this tracker: pass --remote",
        ));
    };
    expect(
        "coordination remote",
        &printed_text(remote.url.as_bytes()),
        expected.remote,
    )?;
    expect("coordination ref", &ctx.ws.ref_name()?, expected.ref_name)?;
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

fn expect(what: &str, actual: &str, expected: Option<&OsStr>) -> Result<(), Failure> {
    match expected {
        Some(expected) if expected.as_bytes() != actual.as_bytes() => Err(Failure::new(
            Code::ExpectationMismatch,
            format!(
                "the {what} is {}, not the expected {}: nothing was exchanged",
                repr_str(actual),
                repr_str(&printed_text(expected.as_bytes()))
            ),
        )),
        Some(_) | None => Ok(()),
    }
}
