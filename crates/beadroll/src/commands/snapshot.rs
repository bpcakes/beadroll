use std::os::unix::ffi::OsStrExt as _;
use std::path::PathBuf;

use beadroll_core::id::EventId;
use beadroll_core::json::{Object, Value};
use beadroll_core::projection::{Projection, project};
use beadroll_core::state::State;
use beadroll_core::text::{printed_text, str_of};
use beadroll_store::{
    MetadataRead, ViewError, Workspace, load_journal, load_pending_files, projection, read_texts,
    replica_id,
};

use super::info::{name_shown, pending_ids, remote_shown};
use super::{Context, Failure, Outcome, need_tracker};

const CONSISTENT_READS: usize = 8;

struct SnapshotState {
    frontier: Vec<Value>,
    state: State,
    pending: Vec<Vec<Value>>,
}

pub(crate) fn snapshot(ctx: &Context<'_>) -> Result<Outcome, Failure> {
    let ws = ctx.ws;
    let SnapshotState {
        frontier,
        state: st,
        pending,
    } = consistent_state(ws)?;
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
    result.insert("pending_ownership".into(), pending_ids(&pending));
    let mut lines: Vec<String> = (result.iter())
        .map(|(key, value)| format!("{key}: {}", str_of(value)))
        .collect();
    let issues = issues(&st)?;
    lines.push(format!("issues: {}", issues.len()));
    result.insert("issues".into(), Value::Array(issues));
    Ok(Outcome::new(result, lines).answered_from(st))
}

fn consistent_state(ws: &Workspace) -> Result<SnapshotState, Failure> {
    let mut attempt = 0usize;
    loop {
        attempt += 1;
        let loaded = load_pending_files(ws)?;
        let projected = whole(ws)?;
        let mut kept: Vec<(PathBuf, Vec<Value>)> = Vec::with_capacity(loaded.len());
        for (path, events) in loaded {
            let remaining: Vec<Value> = events
                .into_iter()
                .filter(|event| !in_projection(&projected, event))
                .collect();
            if !remaining.is_empty() {
                kept.push((path, remaining));
            }
        }
        if attempt < CONSISTENT_READS && kept.iter().any(|(path, _)| !path.exists()) {
            continue;
        }
        let frontier = frontier_of(&projected);
        let mut state = projected.into_state();
        let mut pending = Vec::with_capacity(kept.len());
        for (_, events) in kept {
            for event in &events {
                state.add_unconfirmed(event);
            }
            pending.push(events);
        }
        return Ok(SnapshotState {
            frontier,
            state,
            pending,
        });
    }
}

fn in_projection(projected: &Projection, event: &Value) -> bool {
    event
        .get("id")
        .and_then(Value::as_str)
        .and_then(EventId::parse)
        .is_some_and(|id| projected.contains(id))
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

fn whole(ws: &Workspace) -> Result<Projection, Failure> {
    let mut stored = projection(ws)?;
    let uids: Vec<_> = stored.state().issues().map(|issue| issue.uid()).collect();
    if read_texts(ws, stored.state_mut(), uids) {
        return Ok(stored);
    }
    // A write replaced the text file since this projection was stored: replay, so the issues,
    // their texts and the frontier all come from one state of the journal.
    Ok(project(load_journal(ws)?).map_err(ViewError::from)?)
}

fn frontier_of(projection: &Projection) -> Vec<Value> {
    (projection.heads().iter())
        .map(|id| Value::from(id.to_string()))
        .collect()
}
