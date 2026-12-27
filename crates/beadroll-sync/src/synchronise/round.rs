use beadroll_core::json::Object;
use beadroll_core::published::JournalPath;
use beadroll_git::{Oid, PushOutcome};
use beadroll_store::{Sourced, Workspace, WorkspaceLock, relative, segment_files};

use super::{RenameBaseline, SyncFailureKind, nothing_published, refused};
use crate::PublishMode;
use crate::error::Error;
use crate::link::{Link, MergeProgress, Merged, PublishFailure};
use crate::tx::{Deferred, Kept, SweptPending, with_lock_keeping};

pub(super) struct Round {
    pub pulled: i64,
    pub progress: MergeProgress,
    pub failure_kind: SyncFailureKind,
    pub forks: Vec<String>,
    pub outcome: Result<Outcome, Error>,
    pub unwritten: Option<Box<Kept<Sourced>>>,
}

pub(super) enum Outcome {
    Published(Published),
    Contended(Box<Kept<Sourced>>),
}

pub(super) struct Published {
    pub pushed: i64,
    pub repacked: bool,
    pub counts: Object,
    pub state: Box<Kept<Sourced>>,
    pub confirmed: Vec<String>,
    pub local_error: Option<Error>,
}

enum LockOutcome {
    Published {
        pushed: i64,
        repacked: bool,
        counts: Object,
        confirmed: Vec<String>,
        local_error: Option<Error>,
    },
    Contended,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Rebuild {
    Available,
    Used,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Adoption {
    Open,
    Closed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Remedies {
    rebuild: Rebuild,
    adoption: Adoption,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum AfterError {
    Rebuild,
    ConsiderAdoption,
    Stop,
}

impl Rebuild {
    pub(crate) fn consume_for_damage(&mut self, error: &Error) -> bool {
        if matches!(error, Error::SyncRepoDamaged(_)) && matches!(self, Self::Available) {
            *self = Self::Used;
            true
        } else {
            false
        }
    }
}

impl Remedies {
    pub(super) fn untried() -> Self {
        Self {
            rebuild: Rebuild::Available,
            adoption: Adoption::Open,
        }
    }

    pub(super) fn after_exchange(&mut self) {
        self.adoption = Adoption::Closed;
    }

    pub(super) fn after_error(&mut self, error: &Error) -> AfterError {
        if self.rebuild.consume_for_damage(error) {
            return AfterError::Rebuild;
        }
        match std::mem::replace(&mut self.adoption, Adoption::Closed) {
            Adoption::Open => AfterError::ConsiderAdoption,
            Adoption::Closed => AfterError::Stop,
        }
    }
}

pub(super) fn sync_round(
    ws: &Workspace,
    link: &mut Link<'_>,
    baseline: &mut RenameBaseline,
) -> Round {
    let mut pulled = 0;
    let mut progress = MergeProgress::Untouched;
    let mut push_uncertain = SyncFailureKind::BeforeMerge;
    let mut forks = Vec::new();
    let tip = match link.fetch() {
        Ok(tip) => tip,
        Err(error) => {
            return Round {
                pulled,
                progress,
                failure_kind: SyncFailureKind::BeforeMerge,
                forks,
                outcome: Err(error),
                unwritten: None,
            };
        }
    };
    let (locked, kept) = with_lock_keeping(ws, |lock, deferred, out| {
        let mut tip = tip;
        if !SweptPending::read(lock)?.is_empty() {
            tip = link.fetch()?;
        }
        let mut merged = match link.merge_for_sync(tip.as_ref(), baseline, deferred) {
            Ok(merged) => merged,
            Err(failed) => {
                progress = progress.merge(failed.progress);
                if let Some(sourced) = failed.unwritten {
                    out.keep(*sourced);
                }
                return Err(failed.error);
            }
        };
        pulled = merged.pulled;
        progress = progress.merge(merged.progress);
        forks = std::mem::take(&mut merged.facts.forks);
        match publish_merged(
            lock,
            link,
            tip.as_ref(),
            &merged,
            deferred,
            &mut push_uncertain,
        ) {
            Ok(Some(published)) => {
                out.keep(merged.state);
                Ok(LockOutcome::Published {
                    pushed: published.pushed,
                    repacked: published.repacked,
                    counts: published.counts,
                    confirmed: published.confirmed,
                    local_error: published.local_error,
                })
            }
            Ok(None) => {
                out.keep(merged.state);
                Ok(LockOutcome::Contended)
            }
            Err(error) => {
                out.keep(merged.state);
                Err(error)
            }
        }
    });
    let (outcome, unwritten) = round_outcome(locked, kept);
    let failure_kind = if push_uncertain == SyncFailureKind::PushUncertain {
        SyncFailureKind::PushUncertain
    } else if progress == MergeProgress::Merged {
        SyncFailureKind::AfterMerge
    } else {
        SyncFailureKind::BeforeMerge
    };
    Round {
        pulled,
        progress,
        failure_kind,
        forks,
        outcome,
        unwritten,
    }
}

fn round_outcome(
    locked: Result<LockOutcome, Error>,
    kept: Option<Kept<Sourced>>,
) -> (Result<Outcome, Error>, Option<Box<Kept<Sourced>>>) {
    match (locked, kept) {
        (
            Ok(LockOutcome::Published {
                pushed,
                repacked,
                counts,
                confirmed,
                local_error,
            }),
            Some(state),
        ) => (
            Ok(Outcome::Published(Published {
                pushed,
                repacked,
                counts,
                state: Box::new(state),
                confirmed,
                local_error,
            })),
            None,
        ),
        (Ok(LockOutcome::Contended), Some(state)) => {
            (Ok(Outcome::Contended(Box::new(state))), None)
        }
        (Ok(_), None) => (
            Err(Error::Validation("missing merge state".to_owned())),
            None,
        ),
        (Err(error), kept) => (Err(error), kept.map(Box::new)),
    }
}

struct PublishedMerge {
    pushed: i64,
    repacked: bool,
    counts: Object,
    confirmed: Vec<String>,
    local_error: Option<Error>,
}

pub(crate) fn require_tracker(
    lock: &WorkspaceLock<'_>,
    link: &Link<'_>,
    tip: Option<&Oid>,
) -> Result<(), Error> {
    let ws = lock.workspace();
    if tip.is_none()
        && !segment_files(ws)?
            .iter()
            .any(|path| JournalPath::is_canonical_segment(&relative(ws, path)))
    {
        return Err(nothing_published(ws, link.endpoint()));
    }
    Ok(())
}

fn publish_merged(
    lock: &WorkspaceLock<'_>,
    link: &mut Link<'_>,
    tip: Option<&Oid>,
    merged: &Merged<'_>,
    deferred: &Deferred,
    failure_kind: &mut SyncFailureKind,
) -> Result<Option<PublishedMerge>, Error> {
    require_tracker(lock, link, tip)?;
    let confirmed = merged.confirmed()?;
    // Intact twins belong to this round, but a failed replay read must leave them recoverable.
    for path in &merged.facts.intact_pending {
        beadroll_store::remove(path)?;
    }
    let pushed = link.unpublished_after(merged)?;
    // Keep damaged twins through contention so the successful round can recheck replay.
    let mut remaining = SweptPending::read(lock)?;
    remaining.retain(|path| !merged.facts.damaged_pending.contains_key(path));
    let fence = if remaining.is_empty() {
        PublishMode::IfChanged
    } else {
        PublishMode::Fence
    };
    let counts = link.published_counts(None)?;
    let projection = merged.state.as_ref().map(Sourced::projection);
    let outcome =
        match link.publish_with_projection(tip, "sync", None, fence, projection, Some(deferred)) {
            Ok(outcome) => outcome,
            Err(PublishFailure::BeforePush(error)) => return Err(error),
            Err(PublishFailure::AfterPushStarted(error)) => {
                *failure_kind = SyncFailureKind::PushUncertain;
                return Err(error);
            }
        };
    match outcome {
        PushOutcome::Ok => {
            // A local failure after publication cannot change what the remote accepted.
            let mut repacked = false;
            let cleanup = remaining.drop_files().and_then(|()| {
                match link.maintain() {
                    Ok(done) => repacked = done,
                    Err(error) if error.interrupted() => return Err(error),
                    Err(_) => {}
                }
                merged.retire_reported(lock.workspace())
            });
            Ok(Some(PublishedMerge {
                pushed,
                repacked,
                counts,
                confirmed,
                local_error: cleanup.err(),
            }))
        }
        PushOutcome::Refused => Err(refused(link)),
        PushOutcome::Uncertain => {
            *failure_kind = SyncFailureKind::PushUncertain;
            Err(Error::RemoteUnreachable(format!(
                "the push did not complete; nothing was lost, run sync again once the cause is \
                 fixed: {}",
                link.last_error
            )))
        }
        PushOutcome::Rejected => Ok(None),
    }
}
