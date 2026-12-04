//! A prepared attempt owns the events and the answer a lost acknowledgement must recover. Its
//! files outlive this value: an error or process exit leaves recovery to a later fetch and fence.

use std::path::PathBuf;

use beadroll_core::code::Code;
use beadroll_core::json::Value;
use beadroll_store::{
    FileMode, Fired, PublicationState, Workspace, WorkspaceLock, attempt_path, pending_dir,
    pending_paths, private_dirs, remove, write_atomic, write_attempt_file,
};

use super::Mode;
use crate::error::Error;
use crate::link::{Link, MergedTip, PublishMode, PublishOutcome};
use crate::receipts::RetireAfterSuccess;
use crate::synchronise::unmerged;
use crate::tx::confirm_ownership;

/// The store paths belonging to one ownership attempt, derived once at preparation so later
/// confirmation and cross-round recovery neither retain nor drop the attempt's event payload under
/// the store lock.
pub(super) struct AttemptFiles {
    confirmed: PathBuf,
    pending: PathBuf,
    receipt: PathBuf,
}

impl AttemptFiles {
    fn drop_pending(&self) -> Result<(), Error> {
        remove(&self.pending)?;
        remove(&self.receipt)?;
        Ok(())
    }

    /// Completes cleanup for an attempt already confirmed in `claims/`: removes the pending `.json`
    /// twin first (so readers never see a confirmed claim as unconfirmed), retires older deferred
    /// receipts while this attempt's `.command` receipt is still on disk, and removes that receipt
    /// last.
    fn retire_confirmed(&self, stale: RetireAfterSuccess) -> Result<(), Error> {
        remove(&self.pending)?;
        stale.retire()?;
        remove(&self.receipt)?;
        Ok(())
    }
}

/// An uncertain attempt carried across rounds without retaining its decoded event payload.
pub(super) struct UncertainAttempt {
    files: AttemptFiles,
    answer: Mode,
}

pub(super) enum Recovery {
    Ready,
    Awaiting {
        attempt: UncertainAttempt,
        retire: RetireAfterSuccess,
    },
}

pub(super) enum RecoveryCheck {
    /// The earlier uncertain push was confirmed by this round's merge; call `finish` after
    /// recording commitment and saving the merged remote counts so a cleanup failure keeps both
    /// invariants and retry recognition intact.
    Confirmed(RecoveredAttempt),
    /// No attempt was awaiting recovery, or it was not confirmed at the merged head yet.
    Unconfirmed(Recovery),
}

/// A lost-acknowledgement attempt confirmed by a later round's merge, waiting to remove any
/// leftover pending `.json` twin, retire older deferred receipts, and remove its `.command`
/// receipt last.
pub(super) struct RecoveredAttempt {
    attempt: UncertainAttempt,
    retire: RetireAfterSuccess,
}

impl RecoveredAttempt {
    pub(super) fn finish(self) -> Result<Mode, Error> {
        self.attempt.files.retire_confirmed(self.retire)?;
        Ok(self.attempt.answer)
    }
}

impl Recovery {
    /// Consumes recovery state after a merge. An absent file does not mean rejection: only a
    /// successful fence permits the caller to become ready again.
    pub(super) fn check(self) -> RecoveryCheck {
        match self {
            Self::Awaiting { attempt, retire } if attempt.files.confirmed.exists() => {
                RecoveryCheck::Confirmed(RecoveredAttempt { attempt, retire })
            }
            other => RecoveryCheck::Unconfirmed(other),
        }
    }
}

pub(super) enum AttemptOutcome {
    Confirmed(ConfirmedAttempt),
    /// With what git said of the rejection.
    Rejected(String),
    /// With what git said of the refusal.
    Refused(String),
    /// With what git said of the push, when it got as far as one.
    Uncertain {
        attempt: UncertainAttempt,
        detail: Option<String>,
    },
}

/// An accepted attempt confirmed locally (`claims/`) whose pending `.json` twin is removed first
/// while its `.command` receipt stays on disk until any older deferred receipts are retired,
/// preserving retry recognition on cleanup failure without leaving a settled claim marked pending.
pub(super) struct ConfirmedAttempt {
    files: AttemptFiles,
    answer: Mode,
}

impl ConfirmedAttempt {
    /// Drops the confirmed pending `.json` twin, retires `stale` receipts, and then removes this
    /// attempt's `.command` receipt.
    pub(super) fn finish(self, stale: RetireAfterSuccess) -> Result<Mode, Error> {
        self.files.retire_confirmed(stale)?;
        Ok(self.answer)
    }
}

pub(super) struct PendingAttempt<'a> {
    events: &'a [Value],
    files: AttemptFiles,
    answer: Mode,
}

impl<'a> PendingAttempt<'a> {
    /// The receipt is durable before the pending attempt, as required by retry recognition.
    /// Borrows `events` from the lock's deferred storage so the payload is always freed after
    /// unlocking.
    pub(super) fn prepare(
        ws: &Workspace,
        events: &'a [Value],
        signature: &str,
        answer: Mode,
    ) -> Result<Self, Error> {
        let (pending, receipt) = pending_paths(ws, events).ok_or_else(|| {
            Error::Validation("an attempt whose first event has no id".to_owned())
        })?;
        let confirmed = attempt_path(ws, events);
        private_dirs(&pending_dir(ws))?;
        write_atomic(
            &receipt,
            signature.as_bytes(),
            FileMode::Private,
            &ws.settings.failpoints,
        )?;
        write_attempt_file(ws, &pending, events)?;
        Ok(Self {
            events,
            files: AttemptFiles {
                confirmed,
                pending,
                receipt,
            },
            answer,
        })
    }

    /// Acceptance confirms locally before retiring the pending twin. A definite refusal or
    /// rejection retires it immediately; uncertainty retains both files and the saved answer.
    pub(super) fn publish(
        self,
        lock: &WorkspaceLock<'_>,
        link: &mut Link<'_>,
        parent: &MergedTip,
    ) -> Result<AttemptOutcome, Error> {
        let ws = lock.workspace();
        let failpoints = &ws.settings.failpoints;
        failpoints.hit("ownership.before-publish");
        failpoints.hit("claim.before-push");
        let published = link.publish(lock, parent, "claim", self.events, PublishMode::IfChanged);
        let outcome = match published {
            Ok(outcome) => Some(outcome),
            // no push was judged: nothing says whether the remote took one
            Err(error) if error.code() == Code::RemoteUnreachable => None,
            Err(error @ Error::SyncRepoDamaged(_)) => {
                // Local cache damage happens while building objects/trees before `git push`
                // starts (post-push ref bookkeeping is best-effort), so retiring the never-pushed
                // pending files avoids a spurious fence commit on the rebuilt round and leaves no
                // orphan if the rebuild allowance is spent. Best-effort: if cleanup itself fails,
                // the rebuilt round's fence will settle them.
                let _ = self.files.drop_pending();
                return Err(error);
            }
            Err(error) => return Err(error),
        };
        match outcome {
            Some(PublishOutcome::Ok { .. } | PublishOutcome::Unchanged { .. }) => {
                // The remote now holds the local store (including any sequential events appended
                // in this round) and this attempt: clear the unpublished flag before fallible
                // local confirmation or cleanup.
                ws.set_wrote(PublicationState::Published);
                failpoints.hit("ownership.after-publish-ok");
                // the remote holds it now: a failure here is no `IO` that left nothing half-done
                if let Err(error) = confirm_ownership(ws, self.events) {
                    return Err(Error::Store(beadroll_store::Error::io_message(format!(
                        "the remote accepted this, so it stands, but recording it here failed \
                         ({error}): run `bead sync` to record it here"
                    ))));
                }
                if let Some(Fired::Error(code)) = failpoints.hit("ownership.after-confirm") {
                    return Err(Error::injected(code, "ownership.after-confirm"));
                }
                Ok(AttemptOutcome::Confirmed(ConfirmedAttempt {
                    files: self.files,
                    answer: self.answer,
                }))
            }
            Some(PublishOutcome::Refused { detail }) => {
                self.files.drop_pending()?;
                Ok(AttemptOutcome::Refused(detail))
            }
            Some(PublishOutcome::Rejected { detail }) => {
                self.files.drop_pending()?;
                Ok(AttemptOutcome::Rejected(detail))
            }
            Some(PublishOutcome::Unmerged { path, commit }) => {
                // never pushed: the attempt is recorded nowhere, and nothing is left to fence
                self.files.drop_pending()?;
                Err(unmerged(ws, &path, &commit))
            }
            Some(PublishOutcome::Uncertain { detail }) => Ok(self.uncertain(Some(detail))),
            None => Ok(self.uncertain(None)),
        }
    }

    /// The push may have landed: both files and the saved answer are kept for the round that
    /// finds out.
    fn uncertain(self, detail: Option<String>) -> AttemptOutcome {
        AttemptOutcome::Uncertain {
            attempt: UncertainAttempt {
                files: self.files,
                answer: self.answer,
            },
            detail,
        }
    }
}
