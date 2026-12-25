use std::collections::HashMap;
use std::ffi::OsStr;
use std::path::PathBuf;

use beadroll_core::json::{Int, Object, Value};
use beadroll_core::op::{CONFIRMED, PROVISIONAL};
use beadroll_core::state::State;
use beadroll_store::{
    Actor, Endpoint, MetadataRead, PublicationState, SyncMeta, Workspace, ensure_replica_id, remove,
};

use crate::NetworkMode;
use crate::counts::remote_published_counts;
use crate::effects::{completed, suspended};
use crate::error::Error;
use crate::link::Link;
use crate::receipts::Accepted;
use crate::synchronise::{Rebuild, conflict_detail};
use crate::tx::{Tx, WriteResult, locked, with_lock_deferred, writing, writing_state};

mod attempt;
mod on_tracker;
mod protocol;

pub use attempt::Coordinated;
use on_tracker::OnTracker;
use protocol::{Done, Stopped};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Online,
    Offline,
    Local,
}

impl Mode {
    pub fn as_str(self) -> &'static str {
        match self {
            Mode::Online => CONFIRMED,
            Mode::Offline => PROVISIONAL,
            Mode::Local => "local",
        }
    }
}

/// Runs a command that may change ownership, which the remote decides on. Whatever it accepted
/// comes with its receipt, which the caller retires once it has given the answer.
pub fn coordinated<T, E: From<Error>>(
    ws: &Workspace,
    actor: &Actor,
    network_mode: NetworkMode,
    remote: Option<&OsStr>,
    signature: &str,
    build: impl FnMut(&mut Tx<'_>, Mode) -> Result<T, E>,
) -> Result<Coordinated<T>, E> {
    let local = WriteResult::DiscardState;
    coordinate(ws, actor, network_mode, remote, signature, local, build).map(|(done, _)| done)
}

pub fn coordinated_with_state<T, E: From<Error>>(
    ws: &Workspace,
    actor: &Actor,
    network_mode: NetworkMode,
    remote: Option<&OsStr>,
    signature: &str,
    build: impl FnMut(&mut Tx<'_>, Mode) -> Result<T, E>,
) -> Result<(Coordinated<T>, Option<State>), E> {
    let local = WriteResult::KeepState;
    coordinate(ws, actor, network_mode, remote, signature, local, build)
}

// A preview may fetch but must never fence an in-flight push or retire an unanswered receipt.
pub fn preview_ownership(ws: &Workspace, named: Option<&OsStr>) -> Result<Option<State>, Error> {
    let Some(remote) = ws.endpoint(named)? else {
        return Ok(None);
    };
    let mut link = Link::new(ws, &remote)?;
    let mut rebuild = Rebuild::Available;
    loop {
        let result = with_lock_deferred(ws, |_, deferred| {
            let tip = link.fetch()?;
            let merged = link.merge_from(tip.as_ref(), deferred)?;
            drop_confirmed_pending(&merged.facts.confirmed_pending)?;
            note_fetched_for(ws, link.sync_meta(), named, &merged.facts.remote_counts);
            merged.state.release_for_replacement().ok_or_else(|| {
                Error::Validation("missing projection after fetching claims".to_owned())
            })
        });
        match result {
            Ok(sourced) => return Ok(Some(sourced.into_projection().into_state())),
            Err(error) if rebuild.consume_for_damage(&error) => locked(ws, || link.rebuild())?,
            Err(error) => return Err(error),
        }
    }
}

fn local_answer<T, E: From<Error>>(
    ws: &Workspace,
    actor: &Actor,
    mode: Mode,
    local: WriteResult,
    body: impl FnOnce(&mut Tx<'_>) -> Result<T, E>,
) -> Result<(Coordinated<T>, Option<State>), E> {
    let (answer, written) = match local {
        WriteResult::KeepState => writing_state(ws, actor, body)?,
        WriteResult::DiscardState => (writing(ws, actor, body)?, None),
    };
    Ok((Coordinated::Built { mode, answer }, written))
}

fn coordinate<T, E: From<Error>>(
    ws: &Workspace,
    actor: &Actor,
    network_mode: NetworkMode,
    named: Option<&OsStr>,
    signature: &str,
    local: WriteResult,
    mut build: impl FnMut(&mut Tx<'_>, Mode) -> Result<T, E>,
) -> Result<(Coordinated<T>, Option<State>), E> {
    let remote = match connection(ws, network_mode, named).map_err(E::from)? {
        Connection::Remote(remote) => remote,
        Connection::Local(mode) => {
            return local_answer(ws, actor, mode, local, |tx| build(tx, mode));
        }
    };
    let mut on = OnTracker {
        ws,
        link: Link::new(ws, &remote).map_err(E::from)?,
        replica: ensure_replica_id(&ws.settings).map_err(|error| E::from(error.into()))?,
        actor,
        named,
        signature,
        build,
        fetched: HashMap::new(),
        sent: Object::new(),
    };
    let done = match completed(protocol::coordinate(&mut on)) {
        Some(Ok(done)) => done,
        Some(Err(Stopped::Failed(error))) => return Err(error.into()),
        Some(Err(Stopped::Declined(refusal))) => return Err(refusal),
        None => return Err(suspended().into()),
    };
    let answer = match done {
        Done::Built(answer) => Coordinated::Built {
            mode: Mode::Online,
            answer,
        },
        Done::Confirmed {
            answer,
            events,
            attempt,
        } => Coordinated::Confirmed {
            answer,
            accepted: Accepted::new(events, attempt.receipt),
        },
        Done::Recognized(accepted) => Coordinated::Recognized(accepted),
    };
    Ok((answer, None))
}

fn drop_confirmed_pending(paths: &[PathBuf]) -> Result<(), Error> {
    let mut first = None;
    for path in paths {
        if let Err(error) = remove(path)
            && first.is_none()
        {
            first = Some(error.into());
        }
    }
    match first {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

fn contended(link: &Link<'_>) -> Error {
    Error::SyncConflict(format!(
        "the remote journal kept moving; try again{}",
        conflict_detail(link)
    ))
}

fn unresolved(link: &Link<'_>) -> Error {
    Error::Unresolved(format!(
        "an ownership attempt is unsettled and the push that would settle it did \
         not complete ({}); it counts for nothing until `bead sync` can settle it",
        link.last_error
    ))
}

/// It was accepted, but may have been undone since, for instance by a takeover.
fn unresolved_standing(link: &Link<'_>) -> Error {
    Error::WithHint {
        source: Box::new(Error::Unresolved(format!(
            "the remote has accepted this command, but an earlier push from this store could not \
             be ruled out ({})",
            link.last_error
        ))),
        hint: "run this command again to learn whether what it did still stands".to_owned(),
    }
}

fn refused_standing(link: &Link<'_>) -> Error {
    Error::WithHint {
        source: Box::new(Error::RemoteRefused(format!(
            "the remote has accepted this command, but refuses bead's update of {} to rule out \
             an earlier push from this store: {}",
            link.ref_name, link.last_error
        ))),
        hint: "report the refusal to a human; once the remote allows updates, run this command \
               again to learn whether what it did still stands"
            .to_owned(),
    }
}

fn note_remote_published_with(
    ws: &Workspace,
    sync_meta: &SyncMeta,
    counts: &HashMap<String, usize>,
) {
    note_published(ws, sync_meta, remote_published_counts(counts));
}

fn note_published(ws: &Workspace, sync_meta: &SyncMeta, published: Object) {
    ws.record_sync_meta(sync_meta, &[("published", Value::from(published))]);
    ws.set_wrote(PublicationState::Published);
}

fn note_fetched_for(
    ws: &Workspace,
    sync_meta: &SyncMeta,
    named: Option<&OsStr>,
    remote: &HashMap<String, usize>,
) {
    note_fetched_with(ws, || sync_meta.published_to().clone(), named, remote);
}

#[cfg(test)]
fn note_fetched(
    ws: &Workspace,
    endpoint: &Endpoint,
    named: Option<&OsStr>,
    remote: &HashMap<String, usize>,
) {
    note_fetched_with(
        ws,
        || beadroll_store::published_to(ws, endpoint),
        named,
        remote,
    );
}

fn note_fetched_with(
    ws: &Workspace,
    destination: impl Fn() -> Value,
    named: Option<&OsStr>,
    remote: &HashMap<String, usize>,
) {
    let Ok(meta) = ws.metadata(MetadataRead::Lenient) else {
        return;
    };
    let theirs = match meta.value("published_to") {
        Some(to) => *to == destination(),
        None => named.is_none(),
    };
    if !theirs {
        return;
    }
    let counts = meta.published();
    let mut raised: Vec<(&str, Int)> = (remote.iter())
        .map(|(name, &held)| (name.as_str(), Int::from(held as i64)))
        .filter(|(name, held)| {
            let kept = counts.and_then(|counts| counts.count(name));
            kept.is_none_or(|kept| kept < *held)
        })
        .collect();
    if raised.is_empty() {
        drop(meta);
        if ws.settings.git.check().is_ok() {
            let _ = ws.drop_remembered_origin();
        }
        return;
    }
    raised.sort_unstable_by_key(|&(name, _)| name);
    let mut published = match (*meta).clone().into_object().shift_remove("published") {
        Some(Value::Object(published)) => *published,
        _ => Object::new(),
    };
    drop(meta);
    for (name, held) in raised {
        published.insert(name.to_owned(), Value::Int(held));
    }
    let place = ("published_to", destination());
    let _ = ws.save_meta(&[("published", Value::from(published)), place]);
}

enum Connection {
    Remote(Endpoint),
    Local(Mode),
}

fn connection(
    ws: &Workspace,
    network_mode: NetworkMode,
    remote: Option<&OsStr>,
) -> Result<Connection, Error> {
    let remote = ws.endpoint(remote)?;
    Ok(match remote {
        Some(remote) if network_mode == NetworkMode::Online => Connection::Remote(remote),
        Some(_) => Connection::Local(Mode::Offline),
        None => Connection::Local(Mode::Local),
    })
}

#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_schedules;
