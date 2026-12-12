use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;
use std::sync::Arc;

use beadroll_core::id::ReplicaId;
use beadroll_core::json::{Int, Object, Value};
use beadroll_core::metadata::Metadata;
use beadroll_core::projection::Projection;
use beadroll_core::state::State;
use beadroll_core::text::{printed_text, str_of};
use beadroll_store::{
    FileKey, MetadataRead, Sourced, Workspace, layout, load_pending_files, load_pending_files_into,
    pending_files, projection_hydrated, projection_replayed, projection_sourced, replica_id,
};
use beadroll_sync::unpublished_count_from;

use super::info::{name_shown, pending_ids, remote_id_value, snapshot_remote_value};
use super::show::ShownItem;
use super::{Context, Failure, Outcome, OutputMode, need_tracker};

const CONSISTENT_READS: usize = 4;

struct SnapshotState {
    events: i64,
    waiting_events: i64,
    frontier: Vec<Value>,
    state: State,
    pending: Vec<Vec<Value>>,
    meta: Arc<Metadata>,
    machine: Option<ReplicaId>,
    remote: Value,
    remote_id: Value,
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
        machine,
        remote,
        remote_id,
        unpublished,
    } = consistent_state(ws, ctx.output)?;
    let mut result = Object::new();
    result.insert("workspace".into(), Value::from(ws.id.as_str()));
    result.insert(
        "path".into(),
        Value::from(printed_text(ws.dir.as_os_str().as_bytes())),
    );
    result.insert("name".into(), name_shown(ws, &meta, &st));
    result.insert("prefix".into(), st.prefix().cloned().unwrap_or(Value::Null));
    result.insert("remote".into(), remote);
    result.insert("remote_id".into(), remote_id);
    result.insert("ref".into(), Value::from(ws.ref_name()?));
    result.insert("machine".into(), Value::from(machine));
    result.insert(
        "last_sync".into(),
        meta.value("last_sync").cloned().unwrap_or(Value::Null),
    );
    result.insert("events".into(), Value::from(events));
    result.insert("frontier".into(), Value::Array(frontier));
    result.insert("pending_ownership".into(), pending_ids(&pending));
    result.insert("waiting_events".into(), Value::from(waiting_events));
    let integrity: Vec<Value> = st.integrity().iter().map(Value::from).collect();
    result.insert("integrity".into(), Value::Array(integrity));
    match ctx.output {
        OutputMode::Json => {
            let issues = issues(&st)?;
            result.insert("issues".into(), Value::Array(issues));
            Ok(Outcome::new(result, Vec::<String>::new())
                .with_unpublished(unpublished)
                .answered_from(st))
        }
        OutputMode::Human => {
            let mut lines: Vec<String> = (result.iter())
                .map(|(key, value)| format!("{key}: {}", str_of(value)))
                .collect();
            lines.push(format!("issues: {}", st.issues().count()));
            Ok(Outcome::new(Value::Null, lines)
                .with_unpublished(unpublished)
                .answered_from(st))
        }
    }
}

struct ReadMeta {
    meta: Arc<Metadata>,
    machine: Option<ReplicaId>,
    remote: Value,
    remote_id: Value,
    unpublished: Option<Int>,
}

enum LockedRead {
    Ready(Sourced, ReadMeta),
    Failed {
        error: Failure,
        _sourced: Option<Sourced>,
    },
}

fn load_projection(ws: &Workspace, output: OutputMode) -> Result<Sourced, Failure> {
    let sourced = match output {
        OutputMode::Json => projection_hydrated(ws)?,
        OutputMode::Human => projection_sourced(ws)?,
    };
    Ok(sourced)
}

fn read_meta(ws: &Workspace) -> Result<ReadMeta, Failure> {
    let meta = ws.metadata(MetadataRead::Strict)?;
    let machine = replica_id(&ws.settings)?;
    let endpoint = ws.endpoint_from_meta(&meta);
    let unpublished = match &endpoint {
        Ok(Some(ep)) => unpublished_count_from(ws, ep, &meta)?,
        _ => None,
    };
    let remote_id = remote_id_value(ws, &endpoint)?;
    Ok(ReadMeta {
        meta,
        machine,
        remote: snapshot_remote_value(&endpoint),
        remote_id,
        unpublished,
    })
}

fn read_meta_consistent(
    ws: &Workspace,
    meta_path: &Path,
    replica_path: &Path,
) -> Result<ReadMeta, Failure> {
    for _ in 0..CONSISTENT_READS {
        let meta_before = FileKey::of(meta_path);
        let replica_before = FileKey::of(replica_path);
        let read = read_meta(ws)?;
        if FileKey::of(meta_path) == meta_before && FileKey::of(replica_path) == replica_before {
            return Ok(read);
        }
    }
    read_meta(ws)
}

fn locked_read(
    ws: &Workspace,
    meta_path: &Path,
    replica_path: &Path,
    attempts: &mut Vec<Vec<Value>>,
) -> LockedRead {
    if let Err(error) = load_pending_files_into(ws, attempts) {
        return LockedRead::Failed {
            error: error.into(),
            _sourced: None,
        };
    }
    let sourced = match projection_replayed(ws) {
        Ok(sourced) => sourced,
        Err(error) => {
            return LockedRead::Failed {
                error: error.into(),
                _sourced: None,
            };
        }
    };
    if let Err(error) = need_tracker(sourced.state()) {
        return LockedRead::Failed {
            error,
            _sourced: Some(sourced),
        };
    }
    match read_meta_consistent(ws, meta_path, replica_path) {
        Ok(read) => LockedRead::Ready(sourced, read),
        Err(error) => LockedRead::Failed {
            error,
            _sourced: Some(sourced),
        },
    }
}

fn consistent_state(ws: &Workspace, output: OutputMode) -> Result<SnapshotState, Failure> {
    let meta_path = ws.dir.join(layout::META);
    let replica_path = ws.settings.home()?.join(layout::REPLICA);
    for _ in 0..CONSISTENT_READS {
        let meta_before = FileKey::of(&meta_path);
        let replica_before = FileKey::of(&replica_path);
        let sourced = load_projection(ws, output)?;
        need_tracker(sourced.state())?;
        let loaded = load_pending_files(ws)?;
        let read = read_meta(ws)?;
        if sourced.is_current(ws)
            && pending_files(ws)? == loaded.listed
            && FileKey::of(&meta_path) == meta_before
            && FileKey::of(&replica_path) == replica_before
        {
            return Ok(finish_snapshot(
                sourced.into_projection(),
                loaded.attempts,
                read,
            ));
        }
    }
    let mut attempts = Vec::new();
    let locked = {
        let _guard = ws.lock()?;
        locked_read(ws, &meta_path, &replica_path, &mut attempts)
    };
    let (sourced, read) = match locked {
        LockedRead::Ready(sourced, read) => (sourced, read),
        LockedRead::Failed { error, .. } => return Err(error),
    };
    Ok(finish_snapshot(sourced.into_projection(), attempts, read))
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
        machine: read.machine,
        remote: read.remote,
        remote_id: read.remote_id,
        unpublished: read.unpublished,
    }
}

fn issues(st: &State) -> Result<Vec<Value>, Failure> {
    let issues = st.issues_by_key();
    let details = st.details_of(issues.iter().copied());
    let mut shown = Vec::with_capacity(issues.len());
    for issue in issues {
        let hydrated = issue.hydrated()?;
        shown.push(ShownItem::from_hydrated(details.of(hydrated), hydrated).into_value());
    }
    Ok(shown)
}

fn frontier_of(projection: &Projection) -> Vec<Value> {
    (projection.heads().iter())
        .map(|id| Value::from(id.to_string()))
        .collect()
}
