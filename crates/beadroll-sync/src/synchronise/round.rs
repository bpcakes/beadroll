use beadroll_core::json::Object;
use beadroll_git::PushOutcome;
use beadroll_store::{Sourced, Workspace, segment_files, sweep_pending};

use super::{RenameBaseline, nothing_published, refused};
use crate::PublishMode;
use crate::error::Error;
use crate::link::{Link, Merged};
use crate::tx::{SweptPending, with_lock_deferred};

pub(super) struct Round {
    pub pulled: i64,
    pub outcome: Result<Outcome, Error>,
    pub unwritten: Option<BaselineSource>,
}

pub(super) enum Outcome {
    Published(Published),
    Contended(Box<Merged>),
}

pub(super) enum BaselineSource {
    Merged(Box<Merged>),
    Sourced {
        sourced: Box<Sourced>,
        #[cfg(test)]
        _drop_probe: Option<crate::tx::DropProbe>,
    },
}

impl BaselineSource {
    fn from_sourced(ws: &Workspace, sourced: Box<Sourced>) -> Self {
        let _ = ws;
        Self::Sourced {
            sourced,
            #[cfg(test)]
            _drop_probe: crate::link::merge_drop_probe(ws),
        }
    }

    pub(super) fn into_sourced(self) -> Sourced {
        match self {
            Self::Merged(merged) => merged.state,
            Self::Sourced { sourced, .. } => *sourced,
        }
    }
}

pub(super) struct Published {
    pub pushed: i64,
    pub repacked: bool,
    pub counts: Object,
    pub merged: Box<Merged>,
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
    let mut unwritten = None;
    let outcome = (|| {
        let mut tip = link.fetch()?;
        with_lock_deferred(ws, |lock, deferred| {
            if !sweep_pending(lock)?.is_empty() {
                tip = link.fetch()?;
            }
            let merged = match link.merge_for_sync(tip.as_deref(), baseline, deferred) {
                Ok(merged) => merged,
                Err(failed) => {
                    if let Some(sourced) = failed.unwritten {
                        unwritten = Some(BaselineSource::from_sourced(ws, sourced));
                    }
                    return Err(failed.error);
                }
            };
            pulled = merged.pulled;
            let publication = (|| {
                if tip.is_none() && segment_files(ws)?.is_empty() {
                    return Err(nothing_published(ws, &link.endpoint()));
                }
                let pushed = link.unpublished_after(&merged)?;
                let remaining = SweptPending::from_swept(ws, sweep_pending(lock)?);
                let fence = if remaining.any {
                    PublishMode::Fence
                } else {
                    PublishMode::IfChanged
                };
                match link.publish(tip.as_deref(), "sync", &[], fence)? {
                    PushOutcome::Ok => {
                        remaining.drop_files()?;
                        let repacked = link.maintain().unwrap_or(false);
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
                Ok(None) => Ok(Outcome::Contended(Box::new(merged))),
                Err(error) => {
                    if matches!(error, Error::SyncRepoDamaged(_)) {
                        unwritten = Some(BaselineSource::Merged(Box::new(merged)));
                    } else {
                        deferred.push_merged(merged);
                    }
                    Err(error)
                }
            }
        })
    })();
    Round {
        pulled,
        outcome,
        unwritten,
    }
}
