use std::os::unix::ffi::OsStrExt as _;

use beadroll_core::json::{Object, Value};
use beadroll_core::metadata::Metadata;
use beadroll_core::projection::Projection;
use beadroll_core::state::State;
use beadroll_core::text::{printed_text, repr_bytes, str_of};
use beadroll_store::{
    Endpoint, Error as StoreError, MetadataRead, Workspace, dir_entries, load_pending, projection,
    replica_id, segment_files, tracked_config_warning,
};

use super::history::machines_seen;
use super::{Context, Failure, Outcome, VERSION, tracker_name};

pub(crate) fn info(ctx: &Context<'_>) -> Result<Outcome, Failure> {
    let ws = ctx.ws;
    let projection = projection(ws)?;
    let st = projection.state();
    let replica = replica_id(&ws.settings)?;
    let remote = remote_shown(ws);
    let source = if ws.settings.var("BEAD_WORKSPACE").is_some() {
        "BEAD_WORKSPACE"
    } else if ws.config.get("workspace").is_some_and(Value::truthy) {
        "tracked .beadroll.json"
    } else if ws.origin.is_some() {
        "origin url"
    } else {
        "local path"
    };
    let meta = ws.metadata(MetadataRead::Lenient).unwrap_or_default();
    let name = name_shown(ws, &meta, st);
    let mut result = Object::new();
    result.insert("version".into(), Value::from(VERSION));
    result.insert("workspace".into(), Value::from(ws.id.as_str()));
    result.insert("workspace_source".into(), Value::from(source));
    if let Some(warning) = tracked_config_warning(ws)? {
        result.insert("tracked_config_warning".into(), Value::from(warning));
    }
    result.insert("name".into(), name);
    result.insert("prefix".into(), st.prefix().cloned().unwrap_or(Value::Null));
    result.insert(
        "path".into(),
        Value::from(printed_text(ws.dir.as_os_str().as_bytes())),
    );
    result.insert("remote".into(), remote);
    result.insert("ref".into(), Value::from(ws.ref_name()?));
    result.insert("machine".into(), Value::from(replica.clone()));
    result.insert("actor".into(), ctx.actor.value.clone());
    let label = ctx.actor.label(replica.as_deref().unwrap_or("?"));
    result.insert("actor_label".into(), Value::from(label.shown()));
    numbers(ws, &projection, &mut result)?;
    result.insert(
        "last_sync".into(),
        meta.value("last_sync").cloned().unwrap_or(Value::Null),
    );
    let damaged: Vec<Value> = dir_entries(&ws.dir)?
        .iter()
        .filter_map(|path| path.file_name())
        .filter(|name| name.as_bytes().starts_with(b"sync.git.damaged-"))
        .map(|name| Value::from(printed_text(name.as_bytes())))
        .collect();
    if !damaged.is_empty() {
        result.insert("damaged_sync_repos".into(), Value::Array(damaged));
    }
    let lines = result
        .iter()
        .map(|(key, value)| format!("{key}: {}", str_of(value)))
        .collect();
    Ok(Outcome::new(result, lines).answered_from(projection.into_state()))
}

pub(super) fn remote_shown(ws: &Workspace) -> Value {
    remote_value(ws.endpoint(None))
}

pub(super) fn remote_value(endpoint: Result<Option<Endpoint>, StoreError>) -> Value {
    match endpoint {
        Ok(Some(remote)) => match remote.url.to_str() {
            Some(text) => Value::from(text),
            None => Value::from(format!(
                "unknown (non-utf8: {})",
                repr_bytes(remote.url.as_bytes())
            )),
        },
        Ok(None) => Value::Null,
        Err(error) => Value::from(format!("unknown ({}: {error})", error.code().as_str())),
    }
}

pub(super) fn pending_ids(attempts: &[Vec<Value>]) -> Value {
    let pending = attempts
        .iter()
        .flatten()
        .map(|event| event.get("id").cloned().unwrap_or(Value::Null))
        .collect();
    Value::Array(pending)
}

pub(super) fn name_shown(ws: &Workspace, meta: &Metadata, st: &State) -> Value {
    match tracker_name(meta, st) {
        Some(name) => name,
        None => ws
            .name
            .as_ref()
            .map_or(Value::Null, |n| Value::from(printed_text(n.as_bytes()))),
    }
}

fn numbers(ws: &Workspace, projection: &Projection, result: &mut Object) -> Result<(), Failure> {
    let st = projection.state();
    result.insert("issues".into(), Value::from(st.issues().count() as i64));
    let events = projection.event_count();
    result.insert("events".into(), Value::from(events as i64));
    let mut by_machine = Object::new();
    for (replica, (events, _)) in machines_seen(ws, projection)? {
        by_machine.insert(replica, Value::from(events));
    }
    result.insert("events_by_machine".into(), Value::from(by_machine));
    result.insert(
        "segments".into(),
        Value::from(segment_files(ws)?.len() as i64),
    );
    let frontier = (projection.heads().iter())
        .map(|id| Value::from(id.to_string()))
        .collect();
    result.insert("frontier".into(), Value::Array(frontier));
    result.insert("pending_ownership".into(), pending_ids(&load_pending(ws)?));
    result.insert(
        "waiting_events".into(),
        Value::from(st.pending().len() as i64),
    );
    let integrity = st
        .integrity()
        .iter()
        .map(|row| Value::from(row.to_value()))
        .collect();
    result.insert("integrity".into(), Value::Array(integrity));
    let renames = st
        .renames()
        .iter()
        .map(|rename| Value::from(rename.to_value()))
        .collect();
    result.insert("renamed_keys".into(), Value::Array(renames));
    Ok(())
}
