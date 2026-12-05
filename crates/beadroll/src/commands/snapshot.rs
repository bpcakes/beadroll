use std::os::unix::ffi::OsStrExt as _;
use std::sync::Arc;

use beadroll_core::json::{Int, Object, Value};
use beadroll_core::metadata::Metadata;
use beadroll_core::projection::Projection;
use beadroll_core::state::State;
use beadroll_core::text::{printed_text, str_of};
use beadroll_store::{
    FileKey, MetadataRead, Workspace, layout, load_pending_files, pending_files_strict,
    projection_hydrated, replica_id,
};
use beadroll_sync::unpublished_count_from;

use super::info::{name_shown, pending_ids, remote_value};
use super::{Context, Failure, Outcome, need_tracker};

const CONSISTENT_READS: usize = 4;

struct SnapshotState {
    events: i64,
    waiting_events: i64,
    frontier: Vec<Value>,
    state: State,
    pending: Vec<Vec<Value>>,
    meta: Arc<Metadata>,
    remote: Value,
    unpublished: Option<Int>,
}

pub(crate) fn snapshot(ctx: &Context<'_>) -> Result<Outcome, Failure> {
    let ws = ctx.ws;
    let SnapshotState {
        events,
        waiting_events,
        frontier,
        state: st,
        pending,
        meta,
        remote,
        unpublished,
    } = consistent_state(ws)?;
    let mut result = Object::new();
    result.insert("workspace".into(), Value::from(ws.id.as_str()));
    result.insert(
        "path".into(),
        Value::from(printed_text(ws.dir.as_os_str().as_bytes())),
    );
    result.insert("name".into(), name_shown(ws, &meta, &st));
    result.insert("prefix".into(), st.prefix().cloned().unwrap_or(Value::Null));
    result.insert("remote".into(), remote);
    result.insert("ref".into(), Value::from(ws.ref_name()?));
    result.insert("machine".into(), Value::from(replica_id(&ws.settings)?));
    result.insert(
        "last_sync".into(),
        meta.value("last_sync").cloned().unwrap_or(Value::Null),
    );
    result.insert("events".into(), Value::from(events));
    result.insert("frontier".into(), Value::Array(frontier));
    result.insert("pending_ownership".into(), pending_ids(&pending));
    result.insert("waiting_events".into(), Value::from(waiting_events));
    let mut lines: Vec<String> = (result.iter())
        .map(|(key, value)| format!("{key}: {}", str_of(value)))
        .collect();
    let issues = issues(&st)?;
    lines.push(format!("issues: {}", issues.len()));
    result.insert("issues".into(), Value::Array(issues));
    Ok(Outcome::new(result, lines)
        .with_unpublished(unpublished)
        .answered_from(st))
}

struct ReadMeta {
    meta: Arc<Metadata>,
    remote: Value,
    unpublished: Option<Int>,
}

fn read_meta(ws: &Workspace) -> Result<ReadMeta, Failure> {
    let meta_strict = ws.metadata(MetadataRead::Strict);
    let meta = match &meta_strict {
        Ok(meta) => Arc::clone(meta),
        Err(_) => Arc::default(),
    };
    let endpoint = ws.endpoint_from_meta(meta_strict);
    let unpublished = match &endpoint {
        Ok(Some(ep)) if !ep.url.is_empty() => unpublished_count_from(ws, ep, &meta)?,
        _ => None,
    };
    Ok(ReadMeta {
        meta,
        remote: remote_value(endpoint),
        unpublished,
    })
}

fn consistent_state(ws: &Workspace) -> Result<SnapshotState, Failure> {
    let meta_path = ws.dir.join(layout::META);
    for _ in 0..CONSISTENT_READS {
        let meta_before = FileKey::of(&meta_path);
        let loaded = load_pending_files(ws)?;
        let sourced = projection_hydrated(ws)?;
        need_tracker(sourced.state())?;
        let read = read_meta(ws)?;
        if sourced.is_current(ws)
            && pending_files_strict(ws)? == loaded.listed
            && FileKey::of(&meta_path) == meta_before
        {
            return Ok(finish_snapshot(
                sourced.into_projection(),
                loaded.attempts,
                read,
            ));
        }
    }
    let (projected, attempts, read) = {
        let _guard = ws.lock()?;
        let loaded = load_pending_files(ws)?;
        let sourced = projection_hydrated(ws)?;
        need_tracker(sourced.state())?;
        let read = read_meta(ws)?;
        (sourced.into_projection(), loaded.attempts, read)
    };
    Ok(finish_snapshot(projected, attempts, read))
}

fn finish_snapshot(
    projected: Projection,
    pending: Vec<Vec<Value>>,
    read: ReadMeta,
) -> SnapshotState {
    let events = projected.event_count() as i64;
    let frontier = frontier_of(&projected);
    let mut state = projected.into_state();
    let waiting_events = state.pending().len() as i64;
    for attempt in &pending {
        for event in attempt {
            state.add_unconfirmed(event);
        }
    }
    SnapshotState {
        events,
        waiting_events,
        frontier,
        state,
        pending,
        meta: read.meta,
        remote: read.remote,
        unpublished: read.unpublished,
    }
}

fn issues(st: &State) -> Result<Vec<Value>, Failure> {
    let issues = st.issues_by_key();
    let details = st.details_of(issues.iter().copied());
    let mut shown = Vec::with_capacity(issues.len());
    for issue in issues {
        let mut detail = details.of(issue.hydrated()?).into_fields().into_object();
        detail.shift_insert(1, "uid".into(), Value::from(issue.uid().to_string()));
        shown.push(Value::from(detail));
    }
    Ok(shown)
}

fn frontier_of(projection: &Projection) -> Vec<Value> {
    (projection.heads().iter())
        .map(|id| Value::from(id.to_string()))
        .collect()
}
