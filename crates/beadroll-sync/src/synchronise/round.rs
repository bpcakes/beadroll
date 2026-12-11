use beadroll_core::json::Object;
use beadroll_git::PushOutcome;
use beadroll_store::{Sourced, Workspace, WorkspaceLock, segment_files, sweep_pending};

use super::{RenameBaseline, SyncFailureKind, nothing_published, refused};
use crate::PublishMode;
use crate::error::Error;
use crate::link::{Link, MergeProgress, Merged};
use crate::tx::{Kept, SweptPending, with_lock_keeping};

pub(super) struct Round {
    pub pulled: i64,
    pub progress: MergeProgress,
    pub failure_kind: SyncFailureKind,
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
    pub forks: Vec<String>,
    pub confirmed: Vec<String>,
}

enum LockOutcome {
    Published {
        pushed: i64,
        repacked: bool,
        counts: Object,
        forks: Vec<String>,
        confirmed: Vec<String>,
    },
    Contended,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Rebuild {
    Available,
    Used,
}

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

    pub(super) fn after_error(&mut self, attempt: u32, error: &Error) -> AfterError {
        if self.consume_for_damage(error) {
            AfterError::Rebuild
        } else if attempt == 1 {
            AfterError::ConsiderAdoption
        } else {
            AfterError::Stop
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
    let tip = match link.fetch() {
        Ok(tip) => tip,
        Err(error) => {
            return Round {
                pulled,
                progress,
                failure_kind: SyncFailureKind::BeforeMerge,
                outcome: Err(error),
                unwritten: None,
            };
        }
    };
    let (locked, kept) = with_lock_keeping(ws, |lock, deferred, out| {
        let mut tip = tip;
        if !sweep_pending(lock)?.is_empty() {
            tip = link.fetch()?;
        }
        let mut merged = match link.merge_for_sync(tip.as_deref(), baseline, deferred) {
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
        match publish_merged(lock, link, tip.as_deref(), &merged, &mut push_uncertain) {
            Ok(Some(published)) => {
                out.keep(merged.state);
                Ok(LockOutcome::Published {
                    pushed: published.pushed,
                    repacked: published.repacked,
                    counts: published.counts,
                    forks: std::mem::take(&mut merged.facts.forks),
                    confirmed: std::mem::take(&mut merged.facts.confirmed),
                })
            }
            Ok(None) => {
                out.keep(merged.state);
                Ok(LockOutcome::Contended)
            }
            Err(error) => {
                if matches!(error, Error::SyncRepoDamaged(_)) {
                    out.keep(merged.state);
                }
                Err(error)
            }
        }
    });
    let (outcome, unwritten) = match (locked, kept) {
        (
            Ok(LockOutcome::Published {
                pushed,
                repacked,
                counts,
                forks,
                confirmed,
            }),
            Some(state),
        ) => (
            Ok(Outcome::Published(Published {
                pushed,
                repacked,
                counts,
                state: Box::new(state),
                forks,
                confirmed,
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
    };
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
        outcome,
        unwritten,
    }
}

struct PublishedMerge {
    pushed: i64,
    repacked: bool,
    counts: Object,
}

fn publish_merged(
    lock: &WorkspaceLock<'_>,
    link: &mut Link<'_>,
    tip: Option<&str>,
    merged: &Merged<'_>,
    failure_kind: &mut SyncFailureKind,
) -> Result<Option<PublishedMerge>, Error> {
    let ws = lock.workspace();
    if tip.is_none() && segment_files(ws)?.is_empty() {
        return Err(nothing_published(ws, &link.endpoint()));
    }
    let pushed = link.unpublished_after(merged)?;
    let remaining = SweptPending::from_swept(ws, sweep_pending(lock)?);
    let fence = if remaining.any {
        PublishMode::Fence
    } else {
        PublishMode::IfChanged
    };
    match link.publish(tip, "sync", &[], fence)? {
        PushOutcome::Ok => {
            remaining.drop_files()?;
            let repacked = link.maintain().unwrap_or(false);
            let counts = link.published_counts()?;
            Ok(Some(PublishedMerge {
                pushed,
                repacked,
                counts,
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
