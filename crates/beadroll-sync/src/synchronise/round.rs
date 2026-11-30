//! A sync round's progress and outcome, and the recovery allowed between rounds.

use beadroll_core::json::Object;
use beadroll_git::PushOutcome;
use beadroll_store::{Workspace, segment_files, sweep_pending};

use super::{KeysBefore, SyncReport, nothing_published, refused};
use crate::PublishMode;
use crate::error::Error;
use crate::link::{Link, Merged};
use crate::tx::{drop_pending, with_lock};

/// A merge can bring events in before publication fails. Keep that progress on every outcome
/// so a later round's successful report includes what came in before a rebuild.
pub(super) struct Round {
    pub pulled: i64,
    pub outcome: Result<Outcome, Error>,
}

pub(super) enum Outcome {
    Published(Published),
    Contended,
}

/// Only the successful round contributes its outgoing count and maintenance result.
pub(super) struct Published {
    pub pushed: i64,
    pub repacked: bool,
    pub counts: Object,
    pub merged: Box<Merged>,
}

/// Independent of the path Link keeps for the report: recovery spends this allowance once.
pub(super) enum Rebuild {
    Available,
    Used,
}

pub(super) enum AfterError {
    Rebuild,
    ConsiderAdoption,
    Stop,
}

impl Rebuild {
    pub(super) fn after_error(&mut self, attempt: u32, error: &Error) -> AfterError {
        if matches!(error, Error::SyncRepoDamaged(_)) && matches!(self, Self::Available) {
            *self = Self::Used;
            AfterError::Rebuild
        } else if attempt == 1 {
            AfterError::ConsiderAdoption
        } else {
            AfterError::Stop
        }
    }
}

/// Fetch before locking, and fetch again under the lock when pending attempts need the current
/// head. All merge, fence, retirement, maintenance and publication counting stays under that
/// same lock.
pub(super) fn sync_round(
    ws: &Workspace,
    link: &mut Link<'_>,
    report: SyncReport,
    rebuild: &Rebuild,
) -> Round {
    let mut pulled = 0;
    let mut discarded = None;
    let outcome = (|| {
        let mut tip = link.fetch()?;
        with_lock(ws, |lock| {
            if !sweep_pending(lock)?.is_empty() {
                // Also sweeps pending files that are not attempts; settling our own attempts
                // needs the current head, not a snapshot.
                tip = link.fetch()?;
            }
            let merged = link.merge_from(tip.as_deref(), report)?;
            pulled = merged.pulled;
            let publication = (|| {
                if tip.is_none() && segment_files(ws)?.is_empty() {
                    return Err(nothing_published(ws, &link.endpoint()));
                }
                let pushed = link.unpublished_after(&merged)?;
                let fence = if sweep_pending(lock)?.is_empty() {
                    PublishMode::IfChanged
                } else {
                    PublishMode::Fence
                };
                match link.publish(tip.as_deref(), "sync", &[], fence)? {
                    PushOutcome::Ok => {
                        // Absent at a head we just advanced: they can never land.
                        drop_pending(ws, &sweep_pending(lock)?)?;
                        // the publication took effect: maintenance that fails leaves sync.git
                        // unpacked for the next sync, never this one failed
                        let repacked = link.maintain().unwrap_or(false);
                        // Later offline writes must not be counted as part of this publication.
                        let counts = link.published_counts()?;
                        Ok(Some((pushed, repacked, counts)))
                    }
                    PushOutcome::Refused => Err(refused(link)),
                    PushOutcome::Uncertain => Err(Error::RemoteUnreachable(format!(
                        "the push did not complete; nothing was lost, run sync again once the cause is \
                     fixed: {}",
                        link.last_error
                    ))),
                    PushOutcome::Rejected => Ok(None),
                }
            })();
            match publication {
                Ok(Some((pushed, repacked, counts))) => Ok(Outcome::Published(Published {
                    pushed,
                    repacked,
                    counts,
                    merged: Box::new(merged),
                })),
                other => {
                    // A failed or contended round also frees its view after unlocking.
                    discarded = Some(merged);
                    other.map(|_| Outcome::Contended)
                }
            }
        })
    })();
    // a round that wrote nothing keeps the keys it began with before another round, which another
    // process may run a merge before, as the sync reports against the keys of its start: a
    // rejected push, or a damaged `sync.git` a rebuild retries. Taken once the store is let go of,
    // from the state the round began with; an error that ends the sync keeps none
    let again = match &outcome {
        Ok(Outcome::Contended) => true,
        Err(Error::SyncRepoDamaged(_)) => matches!(rebuild, Rebuild::Available),
        _ => false,
    };
    let unwritten = link.unwritten.take();
    // a round that gives way lets go of the store, which another process may sync meanwhile and
    // change a key in with no rename: from here the report compares every key
    if again && let Some(before) = &mut link.keys_before {
        before.unsettle();
    }
    if again && report == SyncReport::Collect && link.keys_before.is_none() {
        let began = (discarded.map(|merged| merged.state)).or(unwritten);
        if let Some(began) = began {
            ws.settings.failpoints.hit("sync.keys-before");
            let mut before = KeysBefore::taken(began.into_projection().into_state());
            before.unsettle();
            link.keys_before = Some(before);
        }
    } else {
        // the merge the round made, whole, after the store is let go of: its last field, a test's
        // probe, goes after its projection
        drop(discarded);
        drop(unwritten);
    }
    Round { pulled, outcome }
}
