//! Ownership changes are conditional updates against the current remote head. Write a receipt and
//! pending attempt first; they count only after remote acceptance. Drop definitely refused
//! pushes. Retain unknown outcomes until a later fetch confirms them or a fence on that head
//! prevents them from landing. Receipts recognise accepted retries by the same actor without
//! applying twice. Backoff never holds the store lock.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::path::PathBuf;

use beadroll_core::json::{Int, Object, Value};
use beadroll_store::{
    Actor, Endpoint, MetadataRead, PublicationState, Workspace, WorkspaceLock, ensure_replica_id,
    published_to, remove, sweep_pending,
};

use crate::error::Error;
use crate::link::{Link, MergeFacts, MergedTip, unmerged};
use crate::receipts::{Receipts, RetireAfterSuccess, Settlement, settle};
use crate::synchronise::{ROUNDS, Rebuild, conflict_detail, pause, refused, refused_attempt};
use crate::tx::{SweptPending, Tx, locked, with_lock_deferred, writing};
use crate::{NetworkMode, PublishMode, PublishOutcome};

mod attempt;
pub use attempt::Coordinated;
use attempt::{AttemptOutcome, PendingAttempt, Recovery, RecoveryCheck};

/// How an ownership change was made.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// Coordinated with the remote, which accepted it.
    Online,
    /// With `--offline`: provisional, not exclusive until claimed online.
    Offline,
    /// On a tracker with no remote.
    Local,
}

impl Mode {
    /// The mode name: online, offline or local.
    pub fn as_str(self) -> &'static str {
        match self {
            Mode::Online => "online",
            Mode::Offline => "offline",
            Mode::Local => "local",
        }
    }
}

/// The result of settling this machine's pending attempts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Settled {
    /// None is left: each was confirmed, or fenced off and dropped.
    Clear,
    /// The head moved before the fence landed: fetch again.
    Moved {
        /// What git said of the fence's rejected push.
        detail: String,
    },
    /// The fence's push did not complete: they stay unsettled.
    Unresolved {
        /// What git said of the fence's push, or its timeout.
        detail: String,
    },
}

/// Settles unknown local attempts after the merge of `parent` has confirmed accepted ones. Fence
/// remaining attempts, which were absent at that head, with a commit on it before dropping them,
/// so an in-flight push cannot land later.
pub fn settle_pending(
    lock: &WorkspaceLock<'_>,
    link: &mut Link<'_>,
    parent: &MergedTip,
) -> Result<Settled, Error> {
    // before any pending file is swept: a head that is not this link's settles nothing
    link.require_workspace_lock(lock)?;
    parent.require_link(link)?;
    let ws = lock.workspace();
    // Free decoded pending payloads before building trees and pushing the fence commit.
    let pending = SweptPending::from_swept(ws, sweep_pending(lock)?);
    if !pending.any {
        return Ok(Settled::Clear);
    }
    match link.publish(lock, parent, "fence", &[], PublishMode::Fence)? {
        PublishOutcome::Ok { .. } | PublishOutcome::Unchanged { .. } => {
            // The fence commit published the local store (including any offline or earlier-round
            // sequential events) to the remote; clear the unpublished flag and record the fence's
            // published counts as best-effort bookkeeping under the store lock before fallible
            // pending cleanup, so a metadata counting failure never aborts a command whose fence
            // and cleanup succeeded.
            ws.set_wrote(PublicationState::Published);
            let endpoint = link.endpoint();
            let _ = published(ws, link, &endpoint);
            pending.drop_files()?;
            Ok(Settled::Clear)
        }
        // the attempts stay pending: the fence that would settle them did not land
        PublishOutcome::Refused { detail } => Err(refused(link.ref_name(), &detail)),
        PublishOutcome::Unmerged { path, commit } => {
            Err(unmerged(lock.workspace(), &path, &commit))
        }
        PublishOutcome::Rejected { detail } => Ok(Settled::Moved { detail }),
        PublishOutcome::Uncertain { detail } => Ok(Settled::Unresolved { detail }),
    }
}

/// Builds and conditionally publishes an ownership change against the current remote head.
/// Offline mode or no remote makes it a local write. A matching accepted receipt signature
/// returns the previous result without executing again.
///
/// Failpoints mark the start of the transaction on the merge's projection
/// (`ownership.before-transaction`), the persisted receipt and attempt (`ownership.before-publish`),
/// impending push (`claim.before-push`), acceptance (`ownership.after-publish-ok`), local
/// confirmation (`ownership.after-confirm`) and backoff. An error after confirmation leaves the
/// pending twin in place.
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

/// [`coordinated`], for a command whose repeat would not find its change made but choose again
/// (`claim --next`): the receipt of the attempt the remote accepted, made now or by an earlier run
/// and recognised under the store lock, stays until the caller has answered and retires it
/// ([`crate::Accepted::retire`]), so that a run stopped before its answer is out is answered for
/// by the next.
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

/// [`coordinated`] and [`coordinated_until_answered`], with what becomes of an accepted attempt's
/// receipt: `receipts`.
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
    // a push of ours that got no answer, with its answer and deferred receipts: it may have landed
    let mut recovery = Recovery::Ready;
    let mut rebuild = Rebuild::Available;
    // what git said of the last push that did not go through
    let mut last_said = String::new();
    for attempt in 1..=ROUNDS {
        let round = with_lock_deferred(ws, |lock, deferred| -> Answered<E> {
            // under the lock: ownership is decided against the head as it is now
            let fetched = link.fetch()?;
            let mut merged = link.merge_from(lock, &fetched, deferred)?;
            let before = settle_before_build(
                lock,
                &mut link,
                &request,
                &merged.tip,
                &merged.facts,
                &mut recovery,
            );
            let stale = match before {
                Ok(BeforeBuild::Build(stale)) => stale,
                Ok(BeforeBuild::Ends(step)) => {
                    deferred.push_merged(merged);
                    return Ok(step);
                }
                Err(error) => {
                    deferred.push_merged(merged);
                    return Err(error.into());
                }
            };
            let parent = merged.tip.clone();
            let remote_counts = std::mem::take(&mut merged.facts.remote_counts);
            // nothing between the merge and here writes the journal, so the projection the merge
            // left is the store's (roll-lqjj.29); `Tx::on_merged` reads the store again if
            // something did (roll-lqjj.37), deferring stale or failed merges past unlock.
            ws.settings.failpoints.hit("ownership.before-transaction");
            let mut tx = Tx::on_merged(ws, actor, merged, deferred)?;
            let built = build(&mut tx, Mode::Online).map_err(Round::Build);
            let (prepared, retained) = tx.prepare();
            deferred.push_spent(retained);
            let prepared = deferred.push_prepared(prepared);
            if built.is_err() {
                // refused, but the fetch took in what the remote holds: that is published
                note_fetched(ws, &remote, named, &remote_counts);
            }
            let answer = built?;
            if prepared.append(ws)? {
                // Sequential records are now durable locally and not yet on the remote; only a
                // subsequent publication (`published`) clears this flag, even if this round later
                // retries and a rebuilt round emits nothing.
                ws.set_wrote(PublicationState::Unpublished);
            }
            if prepared.ownership.is_empty() {
                // nothing to push, so no publication records what the fetch took in: it is the
                // remote's all the same, and not this machine's to publish
                note_fetched(ws, &remote, named, &remote_counts);
                stale.retire()?; // nothing to settle: this command went through
                return Ok(Step::Done(Coordinated::unpushed(answer)));
            }
            let pending = PendingAttempt::prepare(ws, &prepared.ownership, signature, answer)?;
            let outcome = pending.publish(lock, &mut link, &parent)?;
            match outcome {
                AttemptOutcome::Confirmed(confirmed) => {
                    // Remove the confirmed pending twin, retire older receipts, then drop this
                    // attempt's receipt unless `receipts` keeps it until the answer;
                    // `prepared.ownership` stays in `deferred` until unlock.
                    let answer = confirmed.finish(stale, receipts)?;
                    published(ws, &mut link, &remote)?;
                    Ok(Step::Done(answer))
                }
                AttemptOutcome::Refused(detail) => {
                    Err(refused_attempt(link.ref_name(), &detail).into())
                }
                // someone else got there first; decide again against the new head
                AttemptOutcome::Rejected(detail) => Ok(Step::Again(Some(detail))),
                AttemptOutcome::Uncertain { attempt, detail } => {
                    recovery = Recovery::Awaiting {
                        attempt,
                        retire: stale,
                    };
                    Ok(Step::Again(detail))
                }
            }
        });
        match round {
            Ok(Step::Done(answer)) => return Ok(answer),
            Ok(Step::Again(Some(said))) => last_said = said,
            Ok(Step::Again(None)) => {}
            Err(Round::Sync(error)) if rebuild.consume_for_damage(&error) => {
                // once: set the sync repository aside and decide again
                locked(ws, |lock| link.rebuild(lock)).map_err(E::from)?;
                continue;
            }
            Err(Round::Sync(error)) => return Err(error.into()),
            Err(Round::Build(error)) => return Err(error),
        }
        pause(attempt, &ws.settings.failpoints);
    }
    Err(contended(&last_said).into())
}

/// Fixed parameters of one coordinated command across its rounds.
struct RequestContext<'a> {
    remote: &'a Endpoint,
    replica: &'a str,
    actor: &'a Actor,
    signature: &'a str,
    receipts: Receipts,
}

/// Resolves any in-flight recovery, accepted retry receipts, and unsettled local attempts after a
/// round's merge. Returns the round's deferred receipt batch only when a fresh build may proceed.
fn settle_before_build(
    lock: &WorkspaceLock<'_>,
    link: &mut Link<'_>,
    request: &RequestContext<'_>,
    parent: &MergedTip,
    facts: &MergeFacts,
    recovery: &mut Recovery,
) -> Result<BeforeBuild, Error> {
    let ws = lock.workspace();
    let prior = std::mem::replace(recovery, Recovery::Ready);
    match prior.check() {
        RecoveryCheck::Confirmed(recovered) => {
            // The merge confirmed this command's earlier uncertain push on the remote: record
            // commitment and save the completed merge's remote counts before unlinking any
            // confirmed pending twin or retiring receipts.
            ws.record_commit();
            note_remote_published(ws, request.remote, &facts.remote_counts);
            drop_confirmed_pending(&facts.confirmed_pending)?;
            let answer = recovered.finish(request.receipts)?;
            return Ok(BeforeBuild::Ends(Step::Done(answer)));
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
            // An earlier run of this command was accepted: record commitment and save the
            // completed merge's remote counts at recognition, before unlinking any confirmed
            // pending twin or retiring receipts.
            ws.record_commit();
            note_remote_published(ws, request.remote, &facts.remote_counts);
            drop_confirmed_pending(&facts.confirmed_pending)?;
            let accepted = recognized.finish(request.receipts)?;
            let answer = Coordinated {
                mode: Mode::Online,
                accepted,
            };
            return Ok(BeforeBuild::Ends(Step::Done(answer)));
        }
        Ok(Settlement::New(new)) => {
            // Remove confirmed pending twins from this merge before retiring stale receipts or
            // sweeping any still-unconfirmed attempts to fence.
            drop_confirmed_pending(&facts.confirmed_pending)?;
            new.retire_stale()?
        }
        Err(error) => {
            // The merge already verified and installed these attempts in `claims/`; unlink their
            // pending `.json` twins best-effort so readers do not report a confirmed claim as
            // unconfirmed, while preserving the classification error and every `.command` receipt.
            let _ = drop_confirmed_pending(&facts.confirmed_pending);
            return Err(error);
        }
    };
    match settle_pending(lock, link, parent)? {
        Settled::Unresolved { detail } => return Err(unresolved(&detail)),
        Settled::Moved { detail } => return Ok(BeforeBuild::Ends(Step::Again(Some(detail)))),
        Settled::Clear => {}
    }
    // whatever this command had in flight is settled one way or the other
    *recovery = Recovery::Ready;
    Ok(BeforeBuild::Build(retire))
}

/// Removes every confirmed pending `.json` twin, returning the first I/O error (if any) only
/// after attempting all of them so one unremovable path cannot leave other confirmed twins
/// reported as unconfirmed.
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

/// What a round of [`coordinated`] comes to: the command's answer, a reason to decide again, or why
/// it stopped.
type Answered<E> = Result<Step, Round<E>>;

/// Why a round of [`coordinated`] stopped: the protocol's own failure, which one rebuild of a
/// damaged sync repository may cure, or the command's.
enum Round<E> {
    Sync(Error),
    Build(E),
}

fn contended(last_said: &str) -> Error {
    Error::SyncConflict(format!(
        "the remote journal kept moving; try again{}",
        conflict_detail(last_said)
    ))
}

fn unresolved(detail: &str) -> Error {
    Error::Unresolved(format!(
        "an ownership attempt is unsettled and the push that would settle it did \
         not complete ({detail}); it counts for nothing until `bead sync` can settle it"
    ))
}

impl<E> From<Error> for Round<E> {
    fn from(error: Error) -> Round<E> {
        Round::Sync(error)
    }
}

/// The remote has all of this store (after a push made under the current store lock): record
/// local counts as published and clear the unpublished flag.
fn published(ws: &Workspace, link: &mut Link<'_>, remote: &Endpoint) -> Result<(), Error> {
    let counts = link.published_counts()?;
    ws.note_sync(remote, &[("published", Value::from(counts))]);
    ws.set_wrote(PublicationState::Published);
    Ok(())
}

/// Records the remote counts observed by this round's merge (used when recognising an accepted
/// receipt or recovering a lost acknowledgement without pushing under this lock, so intervening
/// local offline writes remain counted as unpublished). Entries are ordered identically to
/// [`Link::published_counts`]: all segments first, then all claims, each in path-component order.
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

/// A command refused after its fetch merged the remote in, or one that went through with nothing
/// of ownership to push (a claim of an issue already held, `claim --next` with nothing ready): each
/// file the remote holds is published as far as the remote holds it, raised and never lowered, so
/// that what the fetch brought (another machine's events) is not counted as this machine's to
/// publish, while what is only here still is. Only `endpoint`'s counts are raised, and saved with
/// it as their place (`published_to`), as `note_sync` saves its own. Counts of another place are
/// left as they are, and so are counts with no place recorded when a remote is `named` for this
/// call: those are the usual remote's, as `unpublished_count` reads them. Bookkeeping, as
/// `note_sync` is: it never turns the refusal into another failure, nor the answer into one.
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

/// What one locked round of [`coordinated`] came to, when it did not fail.
enum Step {
    /// The command went through.
    Done(Coordinated),
    /// Decide again against the head as it is then, with what git said of this round's push when
    /// it said anything.
    Again(Option<String>),
}

/// Settlement either allows a fresh transaction (carrying its deferred receipt batch) or ends the
/// round: the command went through, or the head moved under its fence (with what git said of that).
enum BeforeBuild {
    Build(RetireAfterSuccess),
    Ends(Step),
}

/// Whether this request reaches a coordination remote or writes provisionally on this machine.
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
