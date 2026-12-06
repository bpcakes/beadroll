use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt as _;

use beadroll_core::code::Code;
use beadroll_core::json::{Fields, Object, Value};
use beadroll_core::metadata::Metadata;
use beadroll_core::op::NameOrigin;
use beadroll_core::projection::Projection;
use beadroll_core::state::{Integrity, Rename, State};
use beadroll_core::text::{printed_text, repr_bytes, str_of};
use beadroll_git::safe_display_remote;
use beadroll_store::{
    Endpoint, Error as StoreError, MetadataRead, Workspace, dir_entries, load_pending,
    local_workspace_id, projection, replica_id, segment_files, tracked_config_warning,
};

use super::history::machines_seen;
use super::init::default_prefix;
use super::{Context, Failure, Outcome, VERSION, tracker_name};

struct Info<'a> {
    version: &'static str,
    workspace: String,
    workspace_source: &'static str,
    tracked_config_warning: Option<String>,
    name: Value,
    prefix: Value,
    path: String,
    remote: Value,
    remote_id: Value,
    ref_name: String,
    machine: Option<String>,
    actor: Value,
    actor_label: String,
    issues: usize,
    events: usize,
    events_by_machine: BTreeMap<String, i64>,
    segments: usize,
    frontier: Vec<String>,
    pending_ownership: Value,
    waiting_events: usize,
    integrity: &'a [Integrity],
    renamed_keys: &'a [Rename],
    last_sync: Value,
    damaged_sync_repos: Vec<String>,
}

impl Info<'_> {
    fn into_object(self) -> Object {
        let by_machine: Object = (self.events_by_machine.into_iter())
            .map(|(replica, events)| (replica, Value::from(events)))
            .collect();
        Fields::new()
            .with("version", self.version)
            .with("workspace", self.workspace)
            .with("workspace_source", self.workspace_source)
            .with_some("tracked_config_warning", self.tracked_config_warning)
            .with("name", self.name)
            .with("prefix", self.prefix)
            .with("path", self.path)
            .with("remote", self.remote)
            .with("remote_id", self.remote_id)
            .with("ref", self.ref_name)
            .with("machine", self.machine)
            .with("actor", self.actor)
            .with("actor_label", self.actor_label)
            .with("issues", self.issues as i64)
            .with("events", self.events as i64)
            .with("events_by_machine", by_machine)
            .with("segments", self.segments as i64)
            .with("frontier", self.frontier)
            .with("pending_ownership", self.pending_ownership)
            .with("waiting_events", self.waiting_events as i64)
            .with(
                "integrity",
                self.integrity.iter().map(Value::from).collect::<Vec<_>>(),
            )
            .with(
                "renamed_keys",
                self.renamed_keys
                    .iter()
                    .map(Value::from)
                    .collect::<Vec<_>>(),
            )
            .with("last_sync", self.last_sync)
            .with_non_empty("damaged_sync_repos", self.damaged_sync_repos)
            .into_object()
    }
}

pub(crate) fn info(ctx: &Context<'_>) -> Result<Outcome, Failure> {
    let ws = ctx.ws;
    let projection = projection(ws)?;
    let result = collect(ctx, &projection)?.into_object();
    let lines = result
        .iter()
        .map(|(key, value)| format!("{key}: {}", str_of(value)))
        .collect();
    Ok(Outcome::new(result, lines).answered_from(projection.into_state()))
}

fn remote_value(endpoint: &Result<Option<Endpoint>, StoreError>) -> Value {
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

pub(super) fn snapshot_remote_value(endpoint: &Result<Option<Endpoint>, StoreError>) -> Value {
    match endpoint {
        Ok(Some(remote)) if !remote.url.is_empty() => match safe_display_remote(&remote.url) {
            Some(safe) => match std::str::from_utf8(&safe.bytes) {
                Ok(text) => Value::from(text),
                Err(_) => Value::from(format!("unknown (non-utf8: {})", repr_bytes(&safe.bytes))),
            },
            None => Value::Null,
        },
        Ok(_) => Value::Null,
        Err(error) => Value::from(format!("unknown ({})", error.code().as_str())),
    }
}

pub(super) fn remote_id_value(
    ws: &Workspace,
    endpoint: &Result<Option<Endpoint>, StoreError>,
) -> Result<Value, StoreError> {
    match endpoint {
        Ok(Some(remote)) if !remote.url.is_empty() => Ok(Value::from(ws.remote_id(remote)?)),
        Ok(_) | Err(_) => Ok(Value::Null),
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

pub(super) fn snapshot_name_shown(ws: &Workspace, meta: &Metadata, st: &State) -> Value {
    let fallback = || {
        ws.name
            .as_ref()
            .map_or(Value::Null, |n| Value::from(printed_text(n.as_bytes())))
    };
    let name = match tracker_name(meta, st) {
        Some(Value::Str(name)) => name,
        Some(other) => return other,
        None => return fallback(),
    };
    if is_known_safe_name(ws, st, &name) {
        return Value::from(name);
    }
    if ws.legacy_name.as_deref() == Some(OsStr::new(&name)) {
        return fallback();
    }
    redact_legacy_name(&name).unwrap_or_else(fallback)
}

fn is_known_safe_name(ws: &Workspace, st: &State, name: &str) -> bool {
    if ws.name.as_deref() == Some(OsStr::new(name)) {
        return true;
    }
    if ws.legacy_name.as_deref() == Some(OsStr::new(name)) {
        return false;
    }
    if st.name_origin() == NameOrigin::Local && st.name().and_then(Value::as_str) == Some(name) {
        return true;
    }
    local_workspace_id(&ws.id) && ws.legacy_name.is_none()
}

pub(super) fn check_snapshot_prefix(
    ws: &Workspace,
    meta: &Metadata,
    st: &State,
) -> Result<(), Failure> {
    let Some(Value::Str(prefix)) = st.prefix() else {
        return Ok(());
    };
    if is_credential_derived_prefix(ws, meta, st, prefix) {
        return Err(Failure::new(
            Code::Config,
            "this tracker's issue prefix was derived from a credential-bearing URL, so `bead \
             snapshot` will not emit it; rotate that credential, export the tracker with `bead \
             export`, and start a new tracker with `bead init --tracked --prefix NAME` (updating \
             issue keys before importing)",
        ));
    }
    Ok(())
}

fn is_credential_derived_prefix(ws: &Workspace, meta: &Metadata, st: &State, prefix: &str) -> bool {
    let clean_ws_prefix = ws
        .name
        .as_deref()
        .map(|name| default_prefix(&name.to_string_lossy()));
    if let Some(legacy) = &ws.legacy_name {
        let legacy_prefix = default_prefix(&legacy.to_string_lossy());
        if prefix == legacy_prefix && Some(&legacy_prefix) != clean_ws_prefix.as_ref() {
            return true;
        }
    }
    for stored in [st.name(), meta.value("name")].into_iter().flatten() {
        let Value::Str(name) = stored else {
            continue;
        };
        if is_known_safe_name(ws, st, name) {
            continue;
        }
        let redacted = redact_legacy_name(name);
        if redacted.as_ref().and_then(Value::as_str) == Some(name.as_str()) {
            continue;
        }
        let stored_prefix = default_prefix(name);
        let clean_prefix = redacted
            .as_ref()
            .and_then(Value::as_str)
            .map(default_prefix);
        if prefix == stored_prefix && Some(&stored_prefix) != clean_prefix.as_ref() {
            return true;
        }
    }
    false
}

fn redact_legacy_name(name: &str) -> Option<Value> {
    let trimmed = if name.contains('?') || name.contains(".git#") {
        let cut = name.find(['?', '#']).unwrap_or(name.len());
        let base = name[..cut].strip_suffix(".git").unwrap_or(&name[..cut]);
        if base.is_empty() {
            return None;
        }
        base
    } else {
        name
    };
    let trimmed_bytes = trimmed.as_bytes();
    if let Some(at) = trimmed_bytes.iter().rposition(|b| *b == b'@')
        && trimmed_bytes[..at].contains(&b':')
    {
        return None;
    }
    Some(Value::from(trimmed))
}

fn collect<'a>(ctx: &Context<'_>, projection: &'a Projection) -> Result<Info<'a>, Failure> {
    let ws = ctx.ws;
    let st = projection.state();
    let replica = replica_id(&ws.settings)?;
    let endpoint = ws.endpoint(None);
    let remote = remote_value(&endpoint);
    let remote_id = remote_id_value(ws, &endpoint)?;
    let workspace_source = if ws.settings.var("BEAD_WORKSPACE").is_some() {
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
    let label = ctx.actor.label(replica.as_deref().unwrap_or("?"));
    let events_by_machine = machines_seen(ws, projection)?
        .into_iter()
        .map(|(replica, stats)| (replica, stats.events))
        .collect();
    let frontier = (projection.heads().iter())
        .map(ToString::to_string)
        .collect();
    let pending_ownership = pending_ids(&load_pending(ws)?);
    let damaged_sync_repos = dir_entries(&ws.dir)?
        .iter()
        .filter_map(|path| path.file_name())
        .filter(|name| name.as_bytes().starts_with(b"sync.git.damaged-"))
        .map(|name| printed_text(name.as_bytes()))
        .collect();
    Ok(Info {
        version: VERSION,
        workspace: ws.id.clone(),
        workspace_source,
        tracked_config_warning: tracked_config_warning(ws)?,
        name,
        prefix: st.prefix().cloned().unwrap_or(Value::Null),
        path: printed_text(ws.dir.as_os_str().as_bytes()),
        remote,
        remote_id,
        ref_name: ws.ref_name()?,
        machine: replica,
        actor: ctx.actor.value.clone(),
        actor_label: label.shown(),
        issues: st.issues().count(),
        events: projection.event_count(),
        events_by_machine,
        segments: segment_files(ws)?.len(),
        frontier,
        pending_ownership,
        waiting_events: st.pending().len(),
        integrity: st.integrity(),
        renamed_keys: st.renames(),
        last_sync: meta.value("last_sync").cloned().unwrap_or(Value::Null),
        damaged_sync_repos,
    })
}
