use std::sync::Arc;

use beadroll_core::board::{ActorMeta, BoardOp, BoardProjection};
use beadroll_core::code::Code;
use beadroll_core::id::EventId;
use beadroll_git::{Cancel, Deadline};
use beadroll_store::{BoardBinding, BoardStore, Fired, append_board_events_locked, uuid7};

use super::batch::build_board_event_batch;
use super::{BoardStateValidator, check_own_board_chain};
use crate::board_sync::{BoardPublication, SeededTip, exchange_board, pull_board};
use crate::error::Error;
use crate::tx::with_board_lock_deferred;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BoardWriteMode {
    Online,
    Offline,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BoardTxPlan<T> {
    Emit { op: BoardOp, output: T },
    NoOp { output: T },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BoardWriteWarning {
    pub code: Code,
    pub message: String,
}

#[derive(Debug)]
pub struct BoardWriteOutcome<T> {
    pub value: T,
    pub event_id: Option<EventId>,
    pub checkpoints: Vec<EventId>,
    pub publication: BoardPublication,
    pub binding: BoardBinding,
    pub warnings: Vec<BoardWriteWarning>,
    pub publish_error: Option<Error>,
}

#[derive(Debug)]
pub struct BoardEmitOutcome<T> {
    pub value: T,
    pub event_id: EventId,
    pub checkpoints: Vec<EventId>,
    pub publication: BoardPublication,
    pub binding: BoardBinding,
    pub warnings: Vec<BoardWriteWarning>,
    pub publish_error: Option<Error>,
}

fn is_pre_write_pull_fallback(error: &Error) -> bool {
    !error.interrupted() && error.code() == Code::RemoteUnreachable
}

enum LocalAppendStep<T> {
    NoOp {
        output: T,
        binding: BoardBinding,
    },
    Appended {
        output: T,
        event_id: EventId,
        checkpoints: Vec<EventId>,
        binding: BoardBinding,
        warnings: Vec<BoardWriteWarning>,
    },
}

struct PublishRequest {
    mode: BoardWriteMode,
    effective_deadline: Deadline,
    seeded: Option<SeededTip>,
    pull_fallback_error: Option<Error>,
}

struct AppendedMeta {
    event_id: EventId,
    checkpoints: Vec<EventId>,
    binding: BoardBinding,
}

pub fn emit_board_event<T>(
    store: &BoardStore,
    actor: &ActorMeta,
    mode: BoardWriteMode,
    lock_deadline: Deadline,
    build: impl FnOnce(&BoardProjection, &BoardBinding) -> Result<(BoardOp, T), Error>,
) -> Result<BoardEmitOutcome<T>, Error> {
    let outcome = mutate_board(store, actor, mode, lock_deadline, |projection, binding| {
        let (op, output) = build(projection, binding)?;
        Ok(BoardTxPlan::Emit { op, output })
    })?;
    let Some(event_id) = outcome.event_id else {
        return Err(Error::Validation(
            "board emit transaction returned no event id".to_owned(),
        ));
    };
    Ok(BoardEmitOutcome {
        value: outcome.value,
        event_id,
        checkpoints: outcome.checkpoints,
        publication: outcome.publication,
        binding: outcome.binding,
        warnings: outcome.warnings,
        publish_error: outcome.publish_error,
    })
}

pub fn mutate_board<T>(
    store: &BoardStore,
    actor: &ActorMeta,
    mode: BoardWriteMode,
    lock_deadline: Deadline,
    build: impl FnOnce(&BoardProjection, &BoardBinding) -> Result<BoardTxPlan<T>, Error>,
) -> Result<BoardWriteOutcome<T>, Error> {
    let git_env = &store.workspace().settings.git;
    git_env.check()?;
    let effective_deadline = lock_deadline.min(git_env.deadline());
    let cancel = git_env.cancellation().map(Arc::as_ref);

    let mut warnings: Vec<BoardWriteWarning> = Vec::new();
    let (seeded, pull_fallback_error) =
        pre_write_pull(store, mode, effective_deadline, &mut warnings)?;

    git_env.check()?;
    let local_step = append_under_ws_lock(store, actor, effective_deadline, cancel, build)?;

    let (output, appended) = match local_step {
        LocalAppendStep::NoOp { output, binding } => {
            let publication = match (mode, pull_fallback_error.is_some()) {
                (BoardWriteMode::Online, false) => BoardPublication::Confirmed,
                _ => BoardPublication::Unconfirmed,
            };
            return Ok(BoardWriteOutcome {
                value: output,
                event_id: None,
                checkpoints: Vec::new(),
                publication,
                binding,
                warnings,
                publish_error: pull_fallback_error,
            });
        }
        LocalAppendStep::Appended {
            output,
            event_id,
            checkpoints,
            binding,
            warnings: post_warnings,
        } => {
            warnings.extend(post_warnings);
            (
                output,
                AppendedMeta {
                    event_id,
                    checkpoints,
                    binding,
                },
            )
        }
    };

    Ok(publish_after_append(
        store,
        PublishRequest {
            mode,
            effective_deadline,
            seeded,
            pull_fallback_error,
        },
        output,
        appended,
        warnings,
    ))
}

fn pre_write_pull(
    store: &BoardStore,
    mode: BoardWriteMode,
    effective_deadline: Deadline,
    warnings: &mut Vec<BoardWriteWarning>,
) -> Result<(Option<SeededTip>, Option<Error>), Error> {
    if mode != BoardWriteMode::Online {
        return Ok((None, None));
    }
    let mut pull_validator = BoardStateValidator::new();
    match pull_board(store, &mut pull_validator, effective_deadline) {
        Ok(pulled) => Ok((Some(pulled.seeded_tip()), None)),
        Err(err) if is_pre_write_pull_fallback(&err) => {
            warnings.push(BoardWriteWarning {
                code: err.code(),
                message: format!(
                    "could not pull before writing ({err}); saved locally — run `bead board sync`"
                ),
            });
            Ok((None, Some(err)))
        }
        Err(err) => Err(err),
    }
}

fn append_under_ws_lock<T>(
    store: &BoardStore,
    actor: &ActorMeta,
    effective_deadline: Deadline,
    cancel: Option<&Cancel>,
    build: impl FnOnce(&BoardProjection, &BoardBinding) -> Result<BoardTxPlan<T>, Error>,
) -> Result<LocalAppendStep<T>, Error> {
    with_board_lock_deferred(store, effective_deadline, cancel, |ws_lock, deferred| {
        let proj_guard = deferred.board_projection_locked(ws_lock)?;
        let Some(projection) = proj_guard.as_ref() else {
            return Err(Error::Validation(
                "missing board projection under ws.lock".to_owned(),
            ));
        };
        let binding = ws_lock.binding().clone();
        check_own_board_chain(projection, binding.replica)?;

        let (op, output) = match build(projection, &binding)? {
            BoardTxPlan::NoOp { output } => {
                return Ok(LocalAppendStep::NoOp { output, binding });
            }
            BoardTxPlan::Emit { op, output } => (op, output),
        };

        let batch = build_board_event_batch(projection, binding.replica, actor, op, || {
            uuid7(&ws_lock.workspace().settings.clock)
        })?;

        ws_lock.workspace().settings.git.check()?;
        append_board_events_locked(ws_lock, &batch.lines)?;

        // Durable commit point passed: preserve `batch.event_id` regardless of post-append errors.
        let mut post_warnings = Vec::new();
        drop(proj_guard);

        if let Some(Fired::Error(code)) = ws_lock
            .workspace()
            .settings
            .failpoints
            .hit("board.after-append")
        {
            let err = Error::injected(code, "board.after-append");
            post_warnings.push(BoardWriteWarning {
                code: err.code(),
                message: format!(
                    "saved locally, but post-append cache refresh was interrupted: {err}"
                ),
            });
        } else {
            match deferred.board_projection_locked_report(ws_lock) {
                Ok((_refreshed, Some(cache_err))) => {
                    post_warnings.push(BoardWriteWarning {
                        code: cache_err.code(),
                        message: format!(
                            "saved locally, but failed to update board-projection cache: {cache_err}"
                        ),
                    });
                }
                Ok((_refreshed, None)) => {}
                Err(refresh_err) => {
                    post_warnings.push(BoardWriteWarning {
                        code: refresh_err.code(),
                        message: format!(
                            "saved locally, but failed to refresh board-projection cache: {refresh_err}"
                        ),
                    });
                }
            }
        }

        Ok(LocalAppendStep::Appended {
            output,
            event_id: batch.event_id,
            checkpoints: batch.checkpoints,
            binding,
            warnings: post_warnings,
        })
    })
}

fn publish_after_append<T>(
    store: &BoardStore,
    req: PublishRequest,
    output: T,
    appended: AppendedMeta,
    mut warnings: Vec<BoardWriteWarning>,
) -> BoardWriteOutcome<T> {
    let PublishRequest {
        mode,
        effective_deadline,
        seeded,
        pull_fallback_error,
    } = req;
    if mode == BoardWriteMode::Offline {
        return BoardWriteOutcome {
            value: output,
            event_id: Some(appended.event_id),
            checkpoints: appended.checkpoints,
            publication: BoardPublication::Unconfirmed,
            binding: appended.binding,
            warnings,
            publish_error: None,
        };
    }
    if let Some(pull_err) = pull_fallback_error {
        return BoardWriteOutcome {
            value: output,
            event_id: Some(appended.event_id),
            checkpoints: appended.checkpoints,
            publication: BoardPublication::Unconfirmed,
            binding: appended.binding,
            warnings,
            publish_error: Some(pull_err),
        };
    }
    if let Err(interrupted) = store.workspace().settings.git.check() {
        let err: Error = interrupted.into();
        warnings.push(BoardWriteWarning {
            code: err.code(),
            message: format!(
                "saved locally before publish started, but operation was interrupted ({err}); run `bead board sync`"
            ),
        });
        return BoardWriteOutcome {
            value: output,
            event_id: Some(appended.event_id),
            checkpoints: appended.checkpoints,
            publication: BoardPublication::Unconfirmed,
            binding: appended.binding,
            warnings,
            publish_error: Some(err),
        };
    }

    let mut ex_validator = BoardStateValidator::new();
    match exchange_board(store, &mut ex_validator, seeded, effective_deadline) {
        Ok(ex) => {
            for msg in ex.warnings {
                warnings.push(BoardWriteWarning {
                    code: Code::Io,
                    message: msg,
                });
            }
            BoardWriteOutcome {
                value: output,
                event_id: Some(appended.event_id),
                checkpoints: appended.checkpoints,
                publication: ex.publication,
                binding: ex.binding,
                warnings,
                publish_error: None,
            }
        }
        Err(fail) => {
            for msg in fail.warnings {
                warnings.push(BoardWriteWarning {
                    code: Code::Io,
                    message: msg,
                });
            }
            warnings.push(BoardWriteWarning {
                code: fail.error.code(),
                message: format!(
                    "saved locally (publication: {}); run `bead board sync`: {}",
                    publication_label(fail.publication),
                    fail.error
                ),
            });
            BoardWriteOutcome {
                value: output,
                event_id: Some(appended.event_id),
                checkpoints: appended.checkpoints,
                publication: fail.publication,
                binding: appended.binding,
                warnings,
                publish_error: Some(fail.error),
            }
        }
    }
}

fn publication_label(publication: BoardPublication) -> &'static str {
    match publication {
        BoardPublication::Confirmed => "confirmed",
        BoardPublication::Unconfirmed => "unconfirmed",
        BoardPublication::Unknown => "unknown",
    }
}
