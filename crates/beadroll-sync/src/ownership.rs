use std::collections::HashMap;
use std::ffi::OsStr;
use std::path::PathBuf;

use beadroll_core::json::{Int, Object, Value};
use beadroll_git::PushOutcome;
use beadroll_store::{
    Actor, Endpoint, MetadataRead, PublicationState, Workspace, WorkspaceLock, ensure_replica_id,
    published_to, remove, sweep_pending,
};

use crate::error::Error;
use crate::link::{Link, MergeFacts};
use crate::receipts::{Receipts, RetireAfterSuccess, Settlement, settle};
use crate::synchronise::{ROUNDS, Rebuild, conflict_detail, pause, refused, refused_attempt};
use crate::tx::{SweptPending, Tx, locked, with_lock_deferred, writing};
use crate::{NetworkMode, PublishMode};

mod attempt;
pub use attempt::Coordinated;
use attempt::{AttemptOutcome, PendingAttempt, Recovery, RecoveryCheck};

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
pub enum Settled {
    Clear,
    Moved,
    Unresolved,
}

pub fn settle_pending(
    lock: &WorkspaceLock<'_>,
    link: &mut Link<'_>,
    tip: Option<&str>,
) -> Result<Settled, Error> {
    let ws = lock.workspace();
    let pending = SweptPending::from_swept(ws, sweep_pending(lock)?);
    if !pending.any {
        return Ok(Settled::Clear);
    }
    // Fence pending attempts absent at tip before deleting them so an in-flight push cannot land later.
    match link.publish(tip, "fence", &[], PublishMode::Fence)? {
        PushOutcome::Ok => {
            ws.set_wrote(PublicationState::Published);
            let endpoint = link.endpoint();
            let _ = published(ws, link, &endpoint);
            pending.drop_files()?;
            Ok(Settled::Clear)
        }
        PushOutcome::Refused => Err(refused(link)),
        PushOutcome::Rejected => Ok(Settled::Moved),
        PushOutcome::Uncertain => Ok(Settled::Unresolved),
    }
}

pub fn coordinated<E: From<Error>>(
    ws: &Workspace,
    actor: &Actor,
    network_mode: NetworkMode,
    remote: Option<&OsStr>,
    signature: &str,
    build: impl FnMut(&mut Tx<'_>, Mode) -> Result<Mode, E>,
) -> Result<Mode, E> {
    let receipts = Receipts::Retire;
    coordinate(ws, actor, network_mode, remote, signature, receipts, build).map(|done| done.mode)
}

pub fn coordinated_until_answered<E: From<Error>>(
    ws: &Workspace,
    actor: &Actor,
    remote: Option<&OsStr>,
    signature: &str,
    build: impl FnMut(&mut Tx<'_>, Mode) -> Result<Mode, E>,
) -> Result<Coordinated, E> {
    let (online, receipts) = (NetworkMode::Online, Receipts::UntilAnswered);
    coordinate(ws, actor, online, remote, signature, receipts, build)
}

fn coordinate<E: From<Error>>(
    ws: &Workspace,
    actor: &Actor,
    network_mode: NetworkMode,
    remote: Option<&OsStr>,
    signature: &str,
    receipts: Receipts,
    mut build: impl FnMut(&mut Tx<'_>, Mode) -> Result<Mode, E>,
) -> Result<Coordinated, E> {
    let named = remote;
    let remote = match connection(ws, network_mode, named).map_err(E::from)? {
        Connection::Remote(remote) => remote,
        Connection::Local(mode) => {
            return writing(ws, actor, |tx| build(tx, mode)).map(Coordinated::unpushed);
        }
    };
    let mut link = Link::new(ws, &remote).map_err(E::from)?;
    let replica = ensure_replica_id(&ws.settings).map_err(|e| E::from(e.into()))?;
    let request = RequestContext {
        remote: &remote,
        replica: &replica,
        actor,
        signature,
        receipts,
    };
    let mut recovery = Recovery::Ready;
    let mut rebuild = Rebuild::Available;
    for attempt in 1..=ROUNDS {
        let round = with_lock_deferred(ws, |lock, deferred| -> Answered<E> {
            let tip = link.fetch()?;
            let mut merged = link.merge_from(tip.as_deref(), deferred)?;
            let before = settle_before_build(
                lock,
                &mut link,
                &request,
                tip.as_deref(),
                &merged.facts,
                &mut recovery,
            );
            let stale = match before {
                Ok(BeforeBuild::Build(stale)) => stale,
                Ok(BeforeBuild::Done(answer)) => {
                    deferred.push_merged(merged);
                    return Ok(answer);
                }
                Err(error) => {
                    deferred.push_merged(merged);
                    return Err(error.into());
                }
            };
            let remote_counts = std::mem::take(&mut merged.facts.remote_counts);
            ws.settings.failpoints.hit("ownership.before-transaction");
            let mut tx = Tx::on_merged(ws, actor, merged, deferred)?;
            let built = build(&mut tx, Mode::Online).map_err(Round::Build);
            let (prepared, retained) = tx.prepare();
            deferred.push_spent(retained);
            let prepared = deferred.push_prepared(prepared);
            if built.is_err() {
                note_fetched(ws, &remote, named, &remote_counts);
            }
            let answer = built?;
            if prepared.append(ws)? {
                ws.set_wrote(PublicationState::Unpublished);
            }
            if prepared.ownership.is_empty() {
                note_fetched(ws, &remote, named, &remote_counts);
                stale.retire()?;
                return Ok(Some(Coordinated::unpushed(answer)));
            }
            let pending = PendingAttempt::prepare(ws, &prepared.ownership, signature, answer)?;
            let outcome = pending.publish(ws, &mut link, tip.as_deref())?;
            match outcome {
                AttemptOutcome::Confirmed(confirmed) => {
                    let answer = confirmed.finish(stale, receipts)?;
                    published(ws, &mut link, &remote)?;
                    Ok(Some(answer))
                }
                AttemptOutcome::Refused => Err(refused_attempt(&link).into()),
                AttemptOutcome::Rejected => Ok(None),
                AttemptOutcome::Uncertain(attempt) => {
                    recovery = Recovery::Awaiting {
                        attempt,
                        retire: stale,
                    };
                    Ok(None)
                }
            }
        });
        match round {
            Ok(Some(answer)) => return Ok(answer),
            Ok(None) => {}
            Err(Round::Sync(error)) if rebuild.consume_for_damage(&error) => {
                locked(ws, || link.rebuild()).map_err(E::from)?;
                continue;
            }
            Err(Round::Sync(error)) => return Err(error.into()),
            Err(Round::Build(error)) => return Err(error),
        }
        pause(attempt, &ws.settings.failpoints);
    }
    Err(contended(&link).into())
}

struct RequestContext<'a> {
    remote: &'a Endpoint,
    replica: &'a str,
    actor: &'a Actor,
    signature: &'a str,
    receipts: Receipts,
}

fn settle_before_build(
    lock: &WorkspaceLock<'_>,
    link: &mut Link<'_>,
    request: &RequestContext<'_>,
    tip: Option<&str>,
    facts: &MergeFacts,
    recovery: &mut Recovery,
) -> Result<BeforeBuild, Error> {
    let ws = lock.workspace();
    let prior = std::mem::replace(recovery, Recovery::Ready);
    match prior.check() {
        RecoveryCheck::Confirmed(recovered) => {
            ws.record_commit();
            note_remote_published(ws, request.remote, &facts.remote_counts);
            drop_confirmed_pending(&facts.confirmed_pending)?;
            let answer = recovered.finish(request.receipts)?;
            return Ok(BeforeBuild::Done(Some(answer)));
        }
        RecoveryCheck::Unconfirmed(still) => *recovery = still,
    }
    let retire = match settle(
        ws,
        request.replica,
        request.actor,
        request.signature,
        &facts.confirmed_pending,
    ) {
        Ok(Settlement::Accepted(recognized)) => {
            ws.record_commit();
            note_remote_published(ws, request.remote, &facts.remote_counts);
            drop_confirmed_pending(&facts.confirmed_pending)?;
            let accepted = recognized.finish(request.receipts)?;
            return Ok(BeforeBuild::Done(Some(Coordinated {
                mode: Mode::Online,
                accepted,
            })));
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
    match settle_pending(lock, link, tip)? {
        Settled::Unresolved => return Err(unresolved(link)),
        Settled::Moved => return Ok(BeforeBuild::Done(None)),
        Settled::Clear => {}
    }
    *recovery = Recovery::Ready;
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

type Answered<E> = Result<Option<Coordinated>, Round<E>>;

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

fn published(ws: &Workspace, link: &mut Link<'_>, remote: &Endpoint) -> Result<(), Error> {
    let counts = link.published_counts()?;
    ws.note_sync(remote, &[("published", Value::from(counts))]);
    ws.set_wrote(PublicationState::Published);
    Ok(())
}

fn note_remote_published(ws: &Workspace, remote: &Endpoint, counts: &HashMap<String, usize>) {
    let mut sorted: Vec<(&str, usize)> = counts.iter().map(|(k, &v)| (k.as_str(), v)).collect();
    sorted.sort_unstable_by(|&(a, _), &(b, _)| {
        a.ends_with(".json")
            .cmp(&b.ends_with(".json"))
            .then_with(|| a.split('/').cmp(b.split('/')))
    });
    let mut published = Object::new();
    for (name, held) in sorted {
        published.insert(name.to_owned(), Value::from(held as i64));
    }
    ws.note_sync(remote, &[("published", Value::from(published))]);
    ws.set_wrote(PublicationState::Published);
}

fn note_fetched(
    ws: &Workspace,
    endpoint: &Endpoint,
    named: Option<&OsStr>,
    remote: &HashMap<String, usize>,
) {
    let Ok(meta) = ws.metadata(MetadataRead::Lenient) else {
        return;
    };
    let theirs = match meta.value("published_to") {
        Some(to) => *to == published_to(ws, endpoint),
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
        let _ = ws.drop_remembered_origin();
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
    let place = ("published_to", published_to(ws, endpoint));
    let _ = ws.save_meta(&[("published", Value::from(published)), place]);
}

enum BeforeBuild {
    Build(RetireAfterSuccess),
    Done(Option<Coordinated>),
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
    let remote = ws.endpoint(remote)?.filter(|remote| !remote.url.is_empty());
    Ok(match remote {
        Some(remote) if network_mode == NetworkMode::Online => Connection::Remote(remote),
        Some(_) => Connection::Local(Mode::Offline),
        None => Connection::Local(Mode::Local),
    })
}

#[cfg(test)]
mod tests;
