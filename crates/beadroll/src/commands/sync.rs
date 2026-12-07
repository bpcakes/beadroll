use std::ffi::OsString;

use beadroll_core::code::Code;
use beadroll_core::json::Value;
use beadroll_core::recap::encode_cursor;
use beadroll_store::projection;
use beadroll_sync::synchronise;

use super::{Context, Failure, Outcome};

pub(crate) fn sync(ctx: &Context<'_>, remote: Option<&OsString>) -> Result<Outcome, Failure> {
    let remote = ctx.ws.endpoint(remote.map(OsString::as_os_str))?;
    let Some(remote) = remote.filter(|remote| !remote.url.is_empty()) else {
        return Err(Failure::new(
            Code::NoRemote,
            "no coordination remote known for this tracker: pass --remote",
        ));
    };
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
    let mut value = Value::from(synced);
    if let Value::Object(members) = &mut value
        && let Ok(proj) = projection(ctx.ws)
    {
        members.insert("cursor".into(), Value::from(encode_cursor(proj.heads())));
    }
    Ok(Outcome::new(value, lines))
}
