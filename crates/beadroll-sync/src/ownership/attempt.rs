use std::path::PathBuf;

use beadroll_core::code::Code;
use beadroll_core::json::Value;
use beadroll_core::state::State;
use beadroll_git::PushOutcome;
use beadroll_store::{
    AttemptTarget, Fired, PublicationState, Unflushed, Workspace, drop_unlanded, pending_dir,
    private_dirs, remove, validated_attempt_path, write_atomic_unflushed,
};

use super::Mode;
use crate::error::Error;
use crate::link::{Link, PublishMode};
use crate::receipts::{
    Accepted, AttemptEvent, Receipts, RetireAfterSuccess, read_validated_attempt, summarize_events,
};
use crate::tx::{Deferred, confirm_ownership};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CoordinatedOrigin {
    Built,
    Recognized,
}

#[derive(Debug)]
pub struct Coordinated {
    pub mode: Mode,
    pub origin: CoordinatedOrigin,
    pub accepted: Option<Accepted>,
}

impl Coordinated {
    pub(super) fn unpushed(mode: Mode) -> Coordinated {
        Coordinated {
            mode,
            origin: CoordinatedOrigin::Built,
            accepted: None,
        }
    }

    pub(super) fn recognized(accepted: Option<Accepted>) -> Coordinated {
        Coordinated {
            mode: Mode::Online,
            origin: CoordinatedOrigin::Recognized,
            accepted,
        }
    }

    pub fn accepted_events(&self) -> &[AttemptEvent] {
        self.accepted.as_ref().map_or(&[], Accepted::events)
    }
}

pub(super) struct AttemptFiles {
    confirmed: PathBuf,
    pending: PathBuf,
    receipt: PathBuf,
}

impl AttemptFiles {
    fn drop_pending(&self) -> Result<(), Error> {
        drop_unlanded(&self.pending)?;
        Ok(())
    }

    fn retire_confirmed(
        self,
        events: Vec<AttemptEvent>,
        stale: RetireAfterSuccess,
        receipts: Receipts,
        answer: Mode,
    ) -> Result<Coordinated, Error> {
        remove(&self.pending)?;
        stale.retire()?;
        let accepted = match receipts {
            Receipts::Retire | Receipts::KeepRecognized => {
                remove(&self.receipt)?;
                None
            }
            Receipts::UntilAnswered => Some(Accepted::new(events, self.receipt)),
        };
        Ok(Coordinated {
            mode: answer,
            origin: CoordinatedOrigin::Built,
            accepted,
        })
    }
}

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
    Confirmed(RecoveredAttempt),
    Unconfirmed(Recovery),
}

pub(super) struct RecoveredAttempt {
    attempt: UncertainAttempt,
    retire: RetireAfterSuccess,
}

pub(super) struct ValidatedRecovery {
    files: AttemptFiles,
    events: Vec<AttemptEvent>,
    retire: RetireAfterSuccess,
    answer: Mode,
}

impl RecoveredAttempt {
    pub(super) fn retire_without_events(self, receipts: Receipts) -> Result<Coordinated, Error> {
        let UncertainAttempt { files, answer } = self.attempt;
        files.retire_confirmed(Vec::new(), self.retire, receipts, answer)
    }

    pub(super) fn validate(self) -> Result<ValidatedRecovery, Error> {
        let UncertainAttempt { files, answer } = self.attempt;
        let events = read_validated_attempt(&files.confirmed)?;
        Ok(ValidatedRecovery {
            files,
            events,
            retire: self.retire,
            answer,
        })
    }
}

impl ValidatedRecovery {
    pub(super) fn retire(self, receipts: Receipts) -> Result<Coordinated, Error> {
        self.files
            .retire_confirmed(self.events, self.retire, receipts, self.answer)
    }
}

impl Recovery {
    pub(super) fn check(self) -> RecoveryCheck {
        match self {
            Self::Awaiting { attempt, retire } if attempt.files.confirmed.exists() => {
                RecoveryCheck::Confirmed(RecoveredAttempt { attempt, retire })
            }
            other => RecoveryCheck::Unconfirmed(other),
        }
    }
}

pub(super) enum AttemptOutcome<'a> {
    Confirmed(ConfirmedAttempt<'a>),
    Rejected,
    Refused,
    Uncertain(UncertainAttempt),
}

pub(super) struct ConfirmedAttempt<'a> {
    files: AttemptFiles,
    events: &'a [Value],
    answer: Mode,
}

impl ConfirmedAttempt<'_> {
    pub(super) fn finish(
        self,
        stale: RetireAfterSuccess,
        receipts: Receipts,
    ) -> Result<Coordinated, Error> {
        let events = match receipts {
            Receipts::Retire | Receipts::KeepRecognized => Vec::new(),
            Receipts::UntilAnswered => {
                summarize_events(self.events, &self.files.confirmed.display().to_string())?
            }
        };
        self.files
            .retire_confirmed(events, stale, receipts, self.answer)
    }
}

pub(super) struct PendingAttempt<'a> {
    events: &'a [Value],
    files: AttemptFiles,
    answer: Mode,
}

impl<'a> PendingAttempt<'a> {
    pub(super) fn prepare(
        ws: &Workspace,
        events: &'a [Value],
        signature: &str,
        answer: Mode,
    ) -> Result<Self, Error> {
        let (pending, receipt) = AttemptTarget::pending(ws, events)?;
        let confirmed = validated_attempt_path(ws, events)?.check(ws)?.into_path();
        let pending = pending.check(ws)?;
        let failpoints = &ws.settings.failpoints;
        private_dirs(&pending_dir(ws), failpoints)?;
        let mut unflushed = Unflushed::new();
        write_atomic_unflushed(&receipt, signature.as_bytes(), &mut unflushed, failpoints)?;
        pending.write_unflushed(ws, events, &mut unflushed)?;
        unflushed.flush(failpoints)?;
        Ok(Self {
            events,
            files: AttemptFiles {
                confirmed,
                pending: pending.into_path(),
                receipt,
            },
            answer,
        })
    }

    pub(super) fn publish(
        self,
        ws: &Workspace,
        link: &mut Link<'_>,
        tip: Option<&str>,
        state: Option<&State>,
        deferred: Option<&Deferred>,
    ) -> Result<AttemptOutcome<'a>, Error> {
        let failpoints = &ws.settings.failpoints;
        failpoints.hit("ownership.before-publish");
        failpoints.hit("claim.before-push");
        let outcome = match link.publish_with_state(
            tip,
            "claim",
            self.events,
            PublishMode::IfChanged,
            state,
            deferred,
        ) {
            Ok(outcome) => outcome,
            Err(error) if error.code() == Code::RemoteUnreachable => PushOutcome::Uncertain,
            Err(
                error
                @ (Error::SyncRepoDamaged(_) | Error::RemoteDamaged(_) | Error::Validation(_)),
            ) => {
                let _ = self.files.drop_pending();
                return Err(error);
            }
            Err(error) => return Err(error),
        };
        match outcome {
            PushOutcome::Ok => {
                ws.set_wrote(PublicationState::Published);
                failpoints.hit("ownership.after-publish-ok");
                if let Err(error) = confirm_ownership(ws, self.events) {
                    return Err(accepted_unrecorded(error));
                }
                if let Some(Fired::Error(code)) = failpoints.hit("ownership.after-confirm") {
                    return Err(Error::injected(code, "ownership.after-confirm"));
                }
                Ok(AttemptOutcome::Confirmed(ConfirmedAttempt {
                    files: self.files,
                    events: self.events,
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

    use beadroll_git::IoError;
    use beadroll_store::sweep_pending;
    use beadroll_test_support::events::{Event, id};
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
        let events = [Event::new(&id(1), "claim").replica("0000aa01").json()];
        let attempt = PendingAttempt::prepare(&ws, &events, "{}", Mode::Online).unwrap();
        let receipt = &attempt.files.receipt;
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
