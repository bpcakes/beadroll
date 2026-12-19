use std::path::PathBuf;

use beadroll_core::projection::Projection;
use beadroll_git::{Oid, PushOutcome};
use beadroll_store::{
    AttemptPayload, Fired, PublicationState, Unflushed, Workspace, drop_unlanded, pending_dir,
    private_dirs, remove, write_atomic_unflushed,
};

use super::Mode;
use crate::error::Error;
use crate::link::{Link, PublishFailure, PublishMode};
use crate::receipts::{
    Accepted, AttemptEvent, Receipts, RetireAfterSuccess, read_validated_attempt,
};
use crate::tx::{Deferred, OwnershipAttempt, confirm_ownership};

#[derive(Debug)]
pub enum Coordinated<T> {
    Built { mode: Mode, answer: T },
    Confirmed { answer: T, accepted: Accepted },
    Recognized(Accepted),
}

impl<T> Coordinated<T> {
    pub fn mode(&self) -> Mode {
        match self {
            Self::Built { mode, .. } => *mode,
            Self::Confirmed { .. } | Self::Recognized(_) => Mode::Online,
        }
    }

    pub fn into_accepted(self) -> Option<Accepted> {
        match self {
            Self::Built { .. } => None,
            Self::Confirmed { accepted, .. } | Self::Recognized(accepted) => Some(accepted),
        }
    }
}

pub(super) struct AttemptFiles {
    confirmed: PathBuf,
    pending: PathBuf,
    receipt: PathBuf,
}

impl AttemptFiles {
    pub(super) fn confirmed(&self) -> bool {
        self.confirmed.exists()
    }

    fn drop_pending(&self) -> Result<(), Error> {
        drop_unlanded(&self.pending)?;
        Ok(())
    }

    fn retire<T>(
        self,
        answer: T,
        stale: RetireAfterSuccess,
        events: Option<Vec<AttemptEvent>>,
    ) -> Result<Coordinated<T>, Error> {
        remove(&self.pending)?;
        stale.retire()?;
        match events {
            Some(events) => Ok(Coordinated::Confirmed {
                answer,
                accepted: Accepted::new(events, self.receipt),
            }),
            None => {
                remove(&self.receipt)?;
                Ok(Coordinated::Built {
                    mode: Mode::Online,
                    answer,
                })
            }
        }
    }
}

pub(super) struct Recovery<T> {
    pub(super) files: AttemptFiles,
    pub(super) answer: T,
    pub(super) stale: RetireAfterSuccess,
}

impl<T> Recovery<T> {
    pub(super) fn validate(&self) -> Result<Vec<AttemptEvent>, Error> {
        read_validated_attempt(&self.files.confirmed)
    }

    pub(super) fn retire(self, events: Option<Vec<AttemptEvent>>) -> Result<Coordinated<T>, Error> {
        self.files.retire(self.answer, self.stale, events)
    }
}

pub(super) enum AttemptOutcome {
    Confirmed(AttemptFiles),
    Rejected,
    Refused,
    Uncertain(AttemptFiles),
}

impl AttemptFiles {
    pub(super) fn finish<T>(
        self,
        answer: T,
        attempt: &OwnershipAttempt,
        stale: RetireAfterSuccess,
        receipts: Receipts,
    ) -> Result<Coordinated<T>, Error> {
        let events = match receipts {
            Receipts::KeepRecognized => None,
            Receipts::UntilAnswered => {
                if attempt.summary().is_empty() {
                    return Err(Error::InvalidAcceptedAttempt(format!(
                        "the accepted attempt names no issue ({})",
                        self.confirmed.display()
                    )));
                }
                Some(attempt.summary().to_vec())
            }
        };
        self.retire(answer, stale, events)
    }
}

pub(super) struct PendingAttempt<'a> {
    payload: AttemptPayload<'a>,
    files: AttemptFiles,
}

impl<'a> PendingAttempt<'a> {
    pub(super) fn prepare(
        ws: &Workspace,
        attempt: &'a OwnershipAttempt,
        signature: &str,
    ) -> Result<Self, Error> {
        let payload = attempt.payload()?;
        let (pending, receipt) = payload.pending(ws);
        let confirmed = payload.confirmed(ws).check(ws)?.into_path();
        let pending = pending.check(ws)?;
        let failpoints = &ws.settings.failpoints;
        private_dirs(&pending_dir(ws), failpoints)?;
        let mut unflushed = Unflushed::new();
        write_atomic_unflushed(&receipt, signature.as_bytes(), &mut unflushed, failpoints)?;
        pending.write_unflushed(ws, payload.events(), &mut unflushed)?;
        unflushed.flush(failpoints)?;
        Ok(Self {
            payload,
            files: AttemptFiles {
                confirmed,
                pending: pending.into_path(),
                receipt,
            },
        })
    }

    pub(super) fn publish(
        self,
        ws: &Workspace,
        link: &mut Link<'_>,
        tip: Option<&Oid>,
        projection: Option<&Projection>,
        deferred: &Deferred,
    ) -> Result<AttemptOutcome, Error> {
        let failpoints = &ws.settings.failpoints;
        failpoints.hit("ownership.before-publish");
        failpoints.hit("claim.before-push");
        let outcome = match link.publish_with_projection(
            tip,
            "claim",
            Some(self.payload),
            PublishMode::IfChanged,
            projection,
            Some(deferred),
        ) {
            Ok(outcome) => outcome,
            Err(PublishFailure::BeforePush(error)) => {
                self.files.drop_pending()?;
                return Err(error);
            }
            Err(PublishFailure::AfterPushStarted(error)) if error.interrupted() => {
                return Err(error);
            }
            Err(PublishFailure::AfterPushStarted(error)) => {
                link.last_error = error.to_string();
                PushOutcome::Uncertain
            }
        };
        match outcome {
            PushOutcome::Ok => {
                ws.set_wrote(PublicationState::Published);
                failpoints.hit("ownership.after-publish-ok");
                if let Err(error) = confirm_ownership(ws, self.payload) {
                    return Err(accepted_unrecorded(error));
                }
                if let Some(Fired::Error(code)) = failpoints.hit("ownership.after-confirm") {
                    return Err(Error::injected(code, "ownership.after-confirm"));
                }
                Ok(AttemptOutcome::Confirmed(self.files))
            }
            PushOutcome::Refused | PushOutcome::Rejected => {
                self.files.drop_pending()?;
                Ok(if outcome == PushOutcome::Refused {
                    AttemptOutcome::Refused
                } else {
                    AttemptOutcome::Rejected
                })
            }
            PushOutcome::Uncertain => Ok(AttemptOutcome::Uncertain(self.files)),
        }
    }
}

const ACCEPTED: &str = "the remote accepted this, so it stands (`bead sync` records it here), but \
                        recording it here failed";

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
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt as _;
    use std::path::Path;

    use beadroll_core::code::Code;
    use beadroll_core::op::OpName;
    use beadroll_git::IoError;
    use beadroll_store::Actor;
    use beadroll_store::sweep_pending;
    use beadroll_test_support::events::claim_data;
    use beadroll_test_support::json;
    use beadroll_test_support::{Sandbox, built_bead};

    use super::*;
    use crate::testing::store;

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

    #[test]
    fn a_refused_attempt_whose_receipt_cannot_be_removed_is_left_for_the_next_sweep() {
        let sandbox = Sandbox::new(built_bead());
        let ws = store(&sandbox, "refused");
        let actor = Actor::writable(json!({"agent": "codex"}));
        let mut tx = crate::Tx::new(&ws, &actor).unwrap();
        let data = claim_data("online", 1);
        tx.emit(OpName::Claim, None, data, None).unwrap();
        let attempt = PendingAttempt::prepare(&ws, tx.ownership(), "{}").unwrap();
        let receipt = &attempt.files.receipt;
        std::fs::remove_file(receipt).unwrap();
        std::fs::create_dir(receipt).unwrap();

        assert_eq!(attempt.files.drop_pending().unwrap_err().code(), Code::Io);
        let lock = ws.lock().unwrap();
        assert_eq!(
            sweep_pending(&lock).unwrap(),
            [tx.ownership().payload().unwrap().events()]
        );

        std::fs::remove_dir(receipt).unwrap();
        attempt.files.drop_pending().unwrap();
        assert!(sweep_pending(&lock).unwrap().is_empty());
    }
}
