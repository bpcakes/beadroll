use std::collections::HashMap;
use std::ffi::OsStr;
use std::path::PathBuf;

use beadroll_core::id::ReplicaId;
use beadroll_core::json::{Int, Object, Value};
use beadroll_core::projection::Projection;
use beadroll_core::state::State;
use beadroll_git::{Oid, PushOutcome};
use beadroll_store::{
    Actor, Endpoint, MetadataRead, PublicationState, Sourced, SyncMeta, Workspace, WorkspaceLock,
    ensure_replica_id, remove, sweep_pending,
};

use crate::error::Error;
use crate::link::{Link, Merged};
use crate::receipts::{Receipts, RecognizedRetry, RetireAfterSuccess, Settlement, settle};
use crate::synchronise::{ROUNDS, Rebuild, conflict_detail, pause, refused, refused_attempt};
use crate::tx::{
    Deferred, Spent, SweptPending, Tx, WriteResult, locked, with_lock_deferred, writing,
    writing_state,
};
use crate::{NetworkMode, PublishMode};

mod attempt;
pub use attempt::Coordinated;
use attempt::{AttemptOutcome, PendingAttempt, Recovery};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Online,
    Offline,
    Local,
}

impl Mode {
    pub fn as_str(self) -> &'static str {
        match self {
            Mode::Online => "online",
            Mode::Offline => "offline",
            Mode::Local => "local",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Settled {
    Clear,
    Moved,
    Unresolved,
}

fn settle_pending(
    lock: &WorkspaceLock<'_>,
    link: &mut Link<'_>,
    tip: Option<&Oid>,
    projection: Option<&Projection>,
    deferred: Option<&Deferred>,
) -> Result<Settled, Error> {
    let ws = lock.workspace();
    let pending = SweptPending::from_swept(ws, sweep_pending(lock)?);
    if !pending.any {
        return Ok(Settled::Clear);
    }
    // Fence pending attempts absent at tip before deleting them so an in-flight push cannot land later.
    match link.publish_with_projection(
        tip,
        "fence",
        None,
        PublishMode::Fence,
        projection,
        deferred,
    )? {
        PushOutcome::Ok => {
            ws.set_wrote(PublicationState::Published);
            let _ = published(ws, link);
            pending.drop_files()?;
            Ok(Settled::Clear)
        }
        PushOutcome::Refused => Err(refused(link)),
        PushOutcome::Rejected => Ok(Settled::Moved),
        PushOutcome::Uncertain => Ok(Settled::Unresolved),
    }
}

pub fn coordinated_for_answer<T, E: From<Error>>(
    ws: &Workspace,
    actor: &Actor,
    network_mode: NetworkMode,
    remote: Option<&OsStr>,
    signature: &str,
    build: impl FnMut(&mut Tx<'_>, Mode) -> Result<T, E>,
) -> Result<Coordinated<T>, E> {
    let policy = (Receipts::KeepRecognized, WriteResult::DiscardState);
    coordinate(ws, actor, network_mode, remote, signature, policy, build).map(|(done, _)| done)
}

pub fn coordinated_for_answer_with_state<T, E: From<Error>>(
    ws: &Workspace,
    actor: &Actor,
    network_mode: NetworkMode,
    remote: Option<&OsStr>,
    signature: &str,
    build: impl FnMut(&mut Tx<'_>, Mode) -> Result<T, E>,
) -> Result<(Coordinated<T>, Option<State>), E> {
    let policy = (Receipts::KeepRecognized, WriteResult::KeepState);
    coordinate(ws, actor, network_mode, remote, signature, policy, build)
}

pub fn coordinated_until_answered<T, E: From<Error>>(
    ws: &Workspace,
    actor: &Actor,
    remote: Option<&OsStr>,
    signature: &str,
    build: impl FnMut(&mut Tx<'_>, Mode) -> Result<T, E>,
) -> Result<Coordinated<T>, E> {
    let policy = (Receipts::UntilAnswered, WriteResult::DiscardState);
    let online = NetworkMode::Online;
    coordinate(ws, actor, online, remote, signature, policy, build).map(|(done, _)| done)
}

pub fn coordinated_until_answered_with_state<T, E: From<Error>>(
    ws: &Workspace,
    actor: &Actor,
    remote: Option<&OsStr>,
    signature: &str,
    build: impl FnMut(&mut Tx<'_>, Mode) -> Result<T, E>,
) -> Result<(Coordinated<T>, Option<State>), E> {
    let policy = (Receipts::UntilAnswered, WriteResult::KeepState);
    let online = NetworkMode::Online;
    coordinate(ws, actor, online, remote, signature, policy, build)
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
    (receipts, local): (Receipts, WriteResult),
    mut build: impl FnMut(&mut Tx<'_>, Mode) -> Result<T, E>,
) -> Result<(Coordinated<T>, Option<State>), E> {
    let remote = match connection(ws, network_mode, named).map_err(E::from)? {
        Connection::Remote(remote) => remote,
        Connection::Local(mode) => {
            return local_answer(ws, actor, mode, local, |tx| build(tx, mode));
        }
    };
    let mut link = Link::new(ws, &remote).map_err(E::from)?;
    let replica = ensure_replica_id(&ws.settings).map_err(|e| E::from(e.into()))?;
    let request = RequestContext {
        replica,
        actor,
        signature,
        receipts,
    };
    let mut recovery = None;
    let mut rebuild = Rebuild::Available;
    for attempt in 1..=ROUNDS {
        let round = with_lock_deferred(ws, |lock, deferred| -> Answered<T, E> {
            let tip = link.fetch()?;
            let mut merged = link.merge_from(tip.as_ref(), deferred)?;
            let stale = match settle_before_build(
                lock,
                &mut link,
                &request,
                tip.as_ref(),
                &merged,
                deferred,
                &mut recovery,
            )? {
                BeforeBuild::Build(stale) => stale,
                BeforeBuild::Done(outcome) => return Ok(outcome),
            };
            let remote_counts =
                deferred.hold_owned(std::mem::take(&mut merged.facts.remote_counts));
            ws.settings.failpoints.hit("ownership.before-transaction");
            let mut tx = Tx::on_merged(ws, actor, merged, deferred)?;
            let answer = match build(&mut tx, Mode::Online) {
                Ok(answer) => answer,
                Err(error) => {
                    note_fetched_for(ws, link.sync_meta(), named, &remote_counts);
                    return Err(Round::Build(error));
                }
            };
            let (mut prepared, retained) = tx.prepare(deferred);
            let appended = prepared.append(ws)?;
            if appended {
                ws.set_wrote(PublicationState::Unpublished);
            }
            if prepared.ownership.is_empty() {
                note_fetched_for(ws, link.sync_meta(), named, &remote_counts);
                stale.retire()?;
                return Ok(RoundOutcome::Done(Coordinated::Built {
                    mode: Mode::Online,
                    answer,
                }));
            }
            let pending = PendingAttempt::prepare(ws, &prepared.ownership, signature)?;
            let projection = (!appended)
                .then(|| retained.as_ref().and_then(Spent::unmodified_projection))
                .flatten();
            match pending.publish(ws, &mut link, tip.as_ref(), projection, deferred)? {
                AttemptOutcome::Confirmed(confirmed) => {
                    let answer = confirmed.finish(answer, &prepared.ownership, stale, receipts)?;
                    published(ws, &mut link)?;
                    Ok(RoundOutcome::Done(answer))
                }
                AttemptOutcome::Refused => Err(refused_attempt(&link).into()),
                AttemptOutcome::Rejected => Ok(RoundOutcome::Retry),
                AttemptOutcome::Uncertain(files) => {
                    recovery = Some(Recovery {
                        files,
                        answer,
                        stale,
                    });
                    Ok(RoundOutcome::Retry)
                }
            }
        });
        match round {
            Ok(outcome) => {
                if let Some(answer) = outcome.finish(ws)? {
                    return Ok((answer, None));
                }
            }
            Err(Round::Sync(error)) if rebuild.consume_for_damage(&error) => {
                locked(ws, || link.rebuild()).map_err(E::from)?;
                continue;
            }
            Err(Round::Sync(error)) => return Err(error.into()),
            Err(Round::Build(error)) => return Err(error),
        }
        pause(attempt, &ws.settings).map_err(E::from)?;
    }
    Err(contended(&link).into())
}

struct RequestContext<'a> {
    replica: ReplicaId,
    actor: &'a Actor,
    signature: &'a str,
    receipts: Receipts,
}

fn settle_before_build<T>(
    lock: &WorkspaceLock<'_>,
    link: &mut Link<'_>,
    request: &RequestContext<'_>,
    tip: Option<&Oid>,
    merged: &Merged<'_>,
    deferred: &Deferred,
    recovery: &mut Option<Recovery<T>>,
) -> Result<BeforeBuild<T>, Error> {
    let ws = lock.workspace();
    let facts = &merged.facts;
    let projection = merged.state.as_ref().map(Sourced::projection);
    let sync_meta = link.sync_meta().clone();
    let record_confirmation = || {
        ws.record_commit();
        note_remote_published_with(ws, &sync_meta, &facts.remote_counts);
        drop_confirmed_pending(&facts.confirmed_pending)
    };
    if let Some(recovered) = recovery.take_if(|attempt| attempt.files.confirmed()) {
        record_confirmation()?;
        let outcome = match request.receipts {
            Receipts::KeepRecognized => RoundOutcome::Done(recovered.retire(None)?),
            Receipts::UntilAnswered => RoundOutcome::Recovered(recovered),
        };
        return Ok(BeforeBuild::Done(outcome));
    }
    let retire = match settle(
        ws,
        request.replica,
        request.actor,
        request.signature,
        &facts.confirmed_pending,
    ) {
        Ok(Settlement::Accepted(recognized)) => {
            record_confirmation()?;
            return Ok(BeforeBuild::Done(RoundOutcome::Recognized(recognized)));
        }
        Ok(Settlement::New(new)) => {
            drop_confirmed_pending(&facts.confirmed_pending)?;
            new.retire_stale()?
        }
        Err(error) => {
            let _ = drop_confirmed_pending(&facts.confirmed_pending);
            return Err(error);
        }
    };
    match settle_pending(lock, link, tip, projection, Some(deferred))? {
        Settled::Unresolved => return Err(unresolved(link)),
        Settled::Moved => return Ok(BeforeBuild::Done(RoundOutcome::Retry)),
        Settled::Clear => {}
    }
    *recovery = None;
    Ok(BeforeBuild::Build(retire))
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

type Answered<T, E> = Result<RoundOutcome<T>, Round<E>>;

enum Round<E> {
    Sync(Error),
    Build(E),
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

impl<E> From<Error> for Round<E> {
    fn from(error: Error) -> Round<E> {
        Round::Sync(error)
    }
}

fn published(ws: &Workspace, link: &mut Link<'_>) -> Result<(), Error> {
    let counts = link.published_counts()?;
    ws.record_sync_meta(link.sync_meta(), &[("published", Value::from(counts))]);
    ws.set_wrote(PublicationState::Published);
    Ok(())
}

fn note_remote_published_with(
    ws: &Workspace,
    sync_meta: &SyncMeta,
    counts: &HashMap<String, usize>,
) {
    let published = crate::counts::remote_published_counts(counts);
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
    let mut updated = Vec::new();
    let mut added = Vec::new();
    for (name, &held) in remote {
        let held = Int::from(held as i64);
        let kept = counts.and_then(|counts| counts.count(name));
        if kept.is_none_or(|kept| kept < held) {
            if counts.is_some_and(|counts| counts.contains_key(name)) {
                updated.push((name.as_str(), held));
            } else {
                added.push((name.as_str(), held));
            }
        }
    }
    if updated.is_empty() && added.is_empty() {
        drop(meta);
        if ws.settings.git.check().is_ok() {
            let _ = ws.drop_remembered_origin();
        }
        return;
    }
    added.sort_unstable_by_key(|&(name, _)| name);
    let mut published = match (*meta).clone().into_object().shift_remove("published") {
        Some(Value::Object(published)) => *published,
        _ => Object::new(),
    };
    drop(meta);
    for (name, held) in updated.into_iter().chain(added) {
        published.insert(name.to_owned(), Value::Int(held));
    }
    let place = ("published_to", destination());
    let _ = ws.save_meta(&[("published", Value::from(published)), place]);
}

enum RoundOutcome<T> {
    Done(Coordinated<T>),
    Recognized(RecognizedRetry),
    Recovered(Recovery<T>),
    Retry,
}

impl<T> RoundOutcome<T> {
    fn finish(self, ws: &Workspace) -> Result<Option<Coordinated<T>>, Error> {
        let answer = match self {
            Self::Done(answer) => answer,
            Self::Recognized(retry) => {
                let validated = retry.validate()?;
                Coordinated::Recognized(locked(ws, || validated.retire())?)
            }
            Self::Recovered(recovery) => {
                let events = recovery.validate()?;
                locked(ws, || recovery.retire(Some(events)))?
            }
            Self::Retry => return Ok(None),
        };
        Ok(Some(answer))
    }
}

enum BeforeBuild<T> {
    Build(RetireAfterSuccess),
    Done(RoundOutcome<T>),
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
