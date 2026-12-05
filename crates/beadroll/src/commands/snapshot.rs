use std::os::unix::ffi::OsStrExt as _;

use beadroll_core::json::{Object, Value};
use beadroll_core::projection::{Projection, project};
use beadroll_core::state::State;
use beadroll_core::text::{printed_text, str_of};
use beadroll_store::{
    MetadataRead, ViewError, Workspace, load_journal, pending_listed, projection, read_texts,
    replica_id,
};

use super::info::{name_shown, pending_shown, remote_shown};
use super::{Context, Failure, Outcome, need_tracker};

pub(crate) fn snapshot(ctx: &Context<'_>) -> Result<Outcome, Failure> {
    let ws = ctx.ws;
    let (frontier, state) = whole(ws)?;
    let st = pending_listed(ws, state)?;
    need_tracker(&st)?;
    let meta = ws.metadata(MetadataRead::Lenient).unwrap_or_default();
    let mut result = Object::new();
    result.insert("workspace".into(), Value::from(ws.id.as_str()));
    result.insert(
        "path".into(),
        Value::from(printed_text(ws.dir.as_os_str().as_bytes())),
    );
    result.insert("name".into(), name_shown(ws, &meta, &st));
    result.insert("prefix".into(), st.prefix().cloned().unwrap_or(Value::Null));
    result.insert("remote".into(), remote_shown(ws));
    result.insert("ref".into(), Value::from(ws.ref_name()?));
    result.insert("machine".into(), Value::from(replica_id(&ws.settings)?));
    result.insert(
        "last_sync".into(),
        meta.value("last_sync").cloned().unwrap_or(Value::Null),
    );
    result.insert("frontier".into(), Value::Array(frontier));
    result.insert("pending_ownership".into(), pending_shown(ws)?);
    let mut lines: Vec<String> = (result.iter())
        .map(|(key, value)| format!("{key}: {}", str_of(value)))
        .collect();
    let issues = issues(&st)?;
    lines.push(format!("issues: {}", issues.len()));
    result.insert("issues".into(), Value::Array(issues));
    Ok(Outcome::new(result, lines).answered_from(st))
}

fn issues(st: &State) -> Result<Vec<Value>, Failure> {
    let issues = st.issues_by_key();
    let details = st.details_of(issues.iter().copied());
    let mut shown = Vec::with_capacity(issues.len());
    for issue in issues {
        let mut detail = details.of(issue.hydrated()?);
        detail.shift_insert(1, "uid".into(), Value::from(issue.uid().to_string()));
        shown.push(Value::from(detail));
    }
    Ok(shown)
}

fn whole(ws: &Workspace) -> Result<(Vec<Value>, State), Failure> {
    let stored = projection(ws)?;
    let frontier = frontier_of(&stored);
    let mut state = stored.into_state();
    let uids: Vec<_> = state.issues().map(|issue| issue.uid()).collect();
    if read_texts(ws, &mut state, uids) {
        return Ok((frontier, state));
    }
    // A write replaced the text file since this projection was stored: replay, so the issues,
    // their texts and the frontier all come from one state of the journal.
    let replayed = project(load_journal(ws)?).map_err(ViewError::from)?;
    Ok((frontier_of(&replayed), replayed.into_state()))
}

fn frontier_of(projection: &Projection) -> Vec<Value> {
    (projection.heads().iter())
        .map(|id| Value::from(id.to_string()))
        .collect()
}
