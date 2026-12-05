//! A prepared attempt owns the events and the answer a lost acknowledgement must recover. Its
//! files outlive this value: an error or process exit leaves recovery to a later fetch and fence.

use std::path::PathBuf;

use beadroll_core::code::Code;
use beadroll_core::json::Value;
use beadroll_git::PushOutcome;
use beadroll_store::{
    Fired, PublicationState, Unflushed, Workspace, attempt_path, drop_unlanded, pending_dir,
    pending_paths, private_dirs, remove, write_atomic_unflushed, write_attempt_file_unflushed,
};

use super::Mode;
use crate::error::Error;
use crate::link::{Link, PublishMode};
use crate::receipts::{Accepted, Receipts, RetireAfterSuccess};
use crate::tx::confirm_ownership;

/// How a coordinated command went ([`super::coordinated_until_answered`]): how its change was made,
/// and the attempt the remote accepted for it, this run's or an earlier run's it recognised, whose
/// receipt stays until the caller has answered.
#[derive(Debug)]
pub struct Coordinated {
    /// How the change was made.
    pub mode: Mode,
    /// The attempt the remote accepted, its receipt kept: `None` when nothing was pushed.
    pub accepted: Option<Accepted>,
}

impl Coordinated {
    /// A command whose change was made `mode`, with no attempt pushed for it.
    pub(super) fn unpushed(mode: Mode) -> Coordinated {
        Coordinated {
            mode,
            accepted: None,
        }
    }
}

/// The store paths belonging to one ownership attempt, derived once at preparation so later
/// confirmation and cross-round recovery neither retain nor drop the attempt's event payload under
/// the store lock.
pub(super) struct AttemptFiles {
    confirmed: PathBuf,
    pending: PathBuf,
    receipt: PathBuf,
}

impl AttemptFiles {
    /// Removes an attempt that will never land, its receipt first ([`drop_unlanded`]).
    fn drop_pending(&self) -> Result<(), Error> {
        drop_unlanded(&self.pending)?;
        Ok(())
    }

    /// Completes cleanup for an attempt already confirmed in `claims/`: removes the pending `.json`
    /// twin first (so readers never see a confirmed claim as unconfirmed), retires older deferred
    /// receipts while this attempt's `.command` receipt is still on disk, and removes that receipt
    /// last, unless `receipts` keeps it until the command has answered: then the command answers
    /// `answer` with it.
    fn retire_confirmed(
        self,
        stale: RetireAfterSuccess,
        receipts: Receipts,
        answer: Mode,
    ) -> Result<Coordinated, Error> {
        remove(&self.pending)?;
        stale.retire()?;
        let accepted = match receipts {
            Receipts::Retire => {
                remove(&self.receipt)?;
                None
            }
            Receipts::UntilAnswered => Some(Accepted::new(self.confirmed, self.receipt)),
        };
        Ok(Coordinated {
            mode: answer,
            accepted,
        })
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
    pub(super) fn finish(self, receipts: Receipts) -> Result<Coordinated, Error> {
        let UncertainAttempt { files, answer } = self.attempt;
        files.retire_confirmed(self.retire, receipts, answer)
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
    Rejected,
    Refused,
    Uncertain(UncertainAttempt),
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
    /// attempt's `.command` receipt, or keeps it as `receipts` says.
    pub(super) fn finish(
        self,
        stale: RetireAfterSuccess,
        receipts: Receipts,
    ) -> Result<Coordinated, Error> {
        self.files.retire_confirmed(stale, receipts, self.answer)
    }
}

pub(super) struct PendingAttempt<'a> {
    events: &'a [Value],
    files: AttemptFiles,
    answer: Mode,
}

impl<'a> PendingAttempt<'a> {
    /// The receipt is in place before the pending attempt, as required by retry recognition: a
    /// process that dies between them leaves no attempt without its receipt. Both are flushed into
    /// `pending/` at once, after the attempt and before it can be published, so that a power loss
    /// keeps both once either could have reached the remote; before that flush it may keep either,
    /// as nothing has been published yet. Borrows `events` from the lock's deferred storage so the
    /// payload is always freed after unlocking.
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
        let failpoints = &ws.settings.failpoints;
        private_dirs(&pending_dir(ws), failpoints)?;
        let mut unflushed = Unflushed::new();
        write_atomic_unflushed(&receipt, signature.as_bytes(), &mut unflushed, failpoints)?;
        write_attempt_file_unflushed(ws, &pending, events, &mut unflushed)?;
        unflushed.flush(failpoints)?;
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
        ws: &Workspace,
        link: &mut Link<'_>,
        tip: Option<&str>,
    ) -> Result<AttemptOutcome, Error> {
        let failpoints = &ws.settings.failpoints;
        failpoints.hit("ownership.before-publish");
        failpoints.hit("claim.before-push");
        let outcome = match link.publish(tip, "claim", self.events, PublishMode::IfChanged) {
            Ok(outcome) => outcome,
            Err(error) if error.code() == Code::RemoteUnreachable => PushOutcome::Uncertain,
            Err(error @ Error::SyncRepoDamaged(_)) => {
                // Local cache damage happens while building objects/trees before `git push`
                // starts (post-push ref bookkeeping is best-effort), so retiring the never-pushed
                // pending files avoids a spurious fence commit on the rebuilt round and leaves no
                // orphan if the rebuild allowance is spent. Best-effort: if cleanup itself fails,
                // the pending file is what is left, and the rebuilt round's fence settles it.
                let _ = self.files.drop_pending();
                return Err(error);
            }
            Err(error) => return Err(error),
        };
        match outcome {
            PushOutcome::Ok => {
                // The remote now holds the local store (including any sequential events appended
                // in this round) and this attempt: clear the unpublished flag before fallible
                // local confirmation or cleanup.
                ws.set_wrote(PublicationState::Published);
                failpoints.hit("ownership.after-publish-ok");
                // the remote holds it now: a failure here is no `IO` that left nothing half-done
                if let Err(error) = confirm_ownership(ws, self.events) {
                    return Err(accepted_unrecorded(error));
                }
                if let Some(Fired::Error(code)) = failpoints.hit("ownership.after-confirm") {
                    return Err(Error::injected(code, "ownership.after-confirm"));
                }
                Ok(AttemptOutcome::Confirmed(ConfirmedAttempt {
                    files: self.files,
                    answer: self.answer,
                }))
            }
            PushOutcome::Refused | PushOutcome::Rejected => {
                self.files.drop_pending()?;
                Ok(if outcome == PushOutcome::Refused {
                    AttemptOutcome::Refused
                } else {
                    AttemptOutcome::Rejected
                })
            }
            PushOutcome::Uncertain => Ok(AttemptOutcome::Uncertain(UncertainAttempt {
                files: self.files,
                answer: self.answer,
            })),
        }
    }
}

/// What a claim whose confirmation fails after the remote accepted it reports, with `IO`: that it
/// stands and `bead sync` records it here, where a bare `IO`, which leaves nothing half-done, would
/// tell its agent nothing was held. An operating-system error stays the source, with its error
/// number and the path it names.
const ACCEPTED: &str = "the remote accepted this, so it stands (`bead sync` records it here), but \
                        recording it here failed";

/// The error of a confirmation that failed, `error`, once the remote accepted the attempt.
fn accepted_unrecorded(error: Error) -> Error {
    let source = match &error {
        Error::IoContext { source, .. }
        | Error::Store(beadroll_store::Error::Io(source))
        | Error::Store(beadroll_store::Error::Git(beadroll_git::Error::Io(source))) => {
            Some(source.clone())
        }
        _ => None,
    };
    match source {
        Some(source) => Error::io_context(ACCEPTED, source),
        None => Error::Store(beadroll_store::Error::io_message(format!(
            "{ACCEPTED} ({error})"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::ffi::{OsStr, OsString};
    use std::os::unix::ffi::OsStrExt as _;
    use std::path::Path;
    use std::sync::Arc;

    use beadroll_core::json::Object;
    use beadroll_git::IoError;
    use beadroll_store::{Settings, sweep_pending};
    use beadroll_test_support::events::{Event, id};
    use beadroll_test_support::{Sandbox, built_bead};

    use super::*;

    /// A claim the remote accepted whose recording fails with an operating-system error keeps that
    /// error, its number and the path it names, raw bytes and all, under the explanation that the
    /// claim stands; any other failure is quoted in it, and both are `IO`.
    #[test]
    fn an_accepted_claim_whose_recording_fails_keeps_its_os_error() {
        let eio = std::io::Error::from_raw_os_error(5);
        let claims = Path::new(OsStr::from_bytes(b"/store/\xff/events/0000ab01/claims"));
        let source = IoError::at(&eio, claims);
        let failed = Error::Store(beadroll_store::Error::Io(source.clone()));
        let error = accepted_unrecorded(failed);
        assert_eq!(error, Error::io_context(ACCEPTED, source.clone()));
        assert_eq!(error.code(), Code::Io);
        let Error::IoContext { source: kept, .. } = &error else {
            panic!("{error:?}");
        };
        assert_eq!(kept.errno, Some(5));
        assert_eq!(kept.path.as_deref(), Some(claims));
        let shown = error.to_string();
        assert!(shown.starts_with("the remote accepted this"), "{shown}");
        assert!(shown.contains("bead sync"), "{shown}");
        let error = accepted_unrecorded(Error::io_context("context", source));
        assert_eq!(error.code(), Code::Io);
        assert!(
            matches!(
                error,
                Error::IoContext {
                    context: ACCEPTED,
                    ..
                }
            ),
            "{error:?}"
        );
        let error = accepted_unrecorded(Error::Validation("not this".to_owned()));
        assert_eq!(error.code(), Code::Io);
        assert!(error.to_string().ends_with("(not this)"), "{error}");
    }

    /// A refused or rejected attempt goes with its receipt first: when that removal fails, the
    /// attempt is still there for the next sweep to settle, never a receipt left without it.
    #[test]
    fn a_refused_attempt_whose_receipt_cannot_be_removed_is_left_for_the_next_sweep() {
        let sandbox = Sandbox::new(built_bead());
        let home = sandbox.root().join("home");
        let vars = BTreeMap::from([(OsString::from("BEAD_HOME"), home.into_os_string())]);
        let root = sandbox.root();
        let settings =
            Settings::from_process(vars, None, root.as_os_str().into(), root.into(), &|_| None)
                .unwrap();
        let ws = Workspace::new(Arc::new(settings), "refused", None, None, Object::new()).unwrap();
        let events = [Event::new(&id(1), "claim").json()];
        let attempt = PendingAttempt::prepare(&ws, &events, "{}", Mode::Online).unwrap();
        let receipt = &attempt.files.receipt;
        // A directory at the receipt path makes `remove_file` fail portably, even as root.
        std::fs::remove_file(receipt).unwrap();
        std::fs::create_dir(receipt).unwrap();

        assert_eq!(attempt.files.drop_pending().unwrap_err().code(), Code::Io);
        let lock = ws.lock().unwrap();
        assert_eq!(sweep_pending(&lock).unwrap(), std::slice::from_ref(&events));

        std::fs::remove_dir(receipt).unwrap();
        attempt.files.drop_pending().unwrap();
        assert!(sweep_pending(&lock).unwrap().is_empty());
    }
}
