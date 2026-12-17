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

/// Permit pre-write pull offline fallback strictly for genuine transport unavailability during
/// fetch after successful endpoint validation; never swallow endpoint-validation timeouts,
/// cancellations, deadline expirations, lock busyness, manifest/workspace mismatches, or forks.
#[cfg(test)]
pub(super) fn is_pre_write_pull_fallback(error: &Error) -> bool {
    is_pre_write_pull_fallback_inner(error)
}

fn is_pre_write_pull_fallback_inner(error: &Error) -> bool {
    match error {
        Error::RemoteUnreachable(_) => true,
        Error::Injected {
            code: Code::RemoteUnreachable,
            ..
        } => true,
        Error::Store(beadroll_store::Error::Git(beadroll_git::Error::Timeout {
            command, ..
        })) => command == "fetch" || command == "ls-remote",
        Error::WithHint { source, .. } => is_pre_write_pull_fallback_inner(source),
        _ => false,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LocalSyncNeed {
    UpToDate,
    HasUnpublished,
}

enum LocalAppendStep<T> {
    NoOp {
        output: T,
        binding: BoardBinding,
        sync_need: LocalSyncNeed,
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

    let (seeded, pull_fallback_error) = pre_write_pull(store, mode, effective_deadline)?;

    git_env.check()?;
    let local_step = append_under_ws_lock(store, actor, effective_deadline, cancel, build)?;

    let mut warnings: Vec<BoardWriteWarning> = Vec::new();
    let (output, appended) = match local_step {
        LocalAppendStep::NoOp {
            output,
            binding,
            sync_need,
        } => {
            return Ok(finish_noop(
                store,
                PublishRequest {
                    mode,
                    effective_deadline,
                    seeded,
                    pull_fallback_error,
                },
                output,
                binding,
                sync_need,
            ));
        }
        LocalAppendStep::Appended {
            output,
            event_id,
            checkpoints,
            binding,
            warnings: post_warnings,
        } => {
            if let Some(err) = &pull_fallback_error {
                warnings.push(BoardWriteWarning {
                    code: err.code(),
                    message: format!(
                        "could not pull before writing ({err}); saved locally — run `bead board sync`"
                    ),
                });
            }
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
) -> Result<(Option<SeededTip>, Option<Error>), Error> {
    if mode != BoardWriteMode::Online {
        return Ok((None, None));
    }
    let mut pull_validator = BoardStateValidator::new();
    match pull_board(store, &mut pull_validator, effective_deadline) {
        Ok(pulled) => Ok((Some(pulled.seeded_tip()), None)),
        Err(err) if is_pre_write_pull_fallback_inner(&err) => Ok((None, Some(err))),
        Err(err) => Err(err),
    }
}

fn finish_noop<T>(
    store: &BoardStore,
    req: PublishRequest,
    output: T,
    binding: BoardBinding,
    sync_need: LocalSyncNeed,
) -> BoardWriteOutcome<T> {
    let PublishRequest {
        mode,
        effective_deadline,
        seeded,
        pull_fallback_error,
    } = req;
    let mut warnings = Vec::new();
    if let Some(pull_err) = pull_fallback_error {
        warnings.push(BoardWriteWarning {
            code: pull_err.code(),
            message: format!(
                "could not pull before checking board state ({pull_err}); run `bead board sync`"
            ),
        });
        return BoardWriteOutcome {
            value: output,
            event_id: None,
            checkpoints: Vec::new(),
            publication: BoardPublication::Unconfirmed,
            binding,
            warnings,
            publish_error: Some(pull_err),
        };
    }
    if sync_need == LocalSyncNeed::UpToDate {
        return BoardWriteOutcome {
            value: output,
            event_id: None,
            checkpoints: Vec::new(),
            publication: BoardPublication::Confirmed,
            binding,
            warnings,
            publish_error: None,
        };
    }
    if mode == BoardWriteMode::Offline {
        return BoardWriteOutcome {
            value: output,
            event_id: None,
            checkpoints: Vec::new(),
            publication: BoardPublication::Unconfirmed,
            binding,
            warnings,
            publish_error: None,
        };
    }
    // Online no-op with unpublished local state (e.g., prior --offline write): run Exchange so
    // publication reflects actual remote state instead of claiming Confirmed prematurely.
    let mut ex_validator = BoardStateValidator::new();
    match exchange_board(store, &mut ex_validator, seeded, effective_deadline) {
        Ok(ex) => {
            push_exchange_warnings(&mut warnings, ex.warnings, Code::Io);
            BoardWriteOutcome {
                value: output,
                event_id: None,
                checkpoints: Vec::new(),
                publication: ex.publication,
                binding: ex.binding,
                warnings,
                publish_error: None,
            }
        }
        Err(fail) => {
            push_exchange_warnings(&mut warnings, fail.warnings, fail.error.code());
            warnings.push(format_exchange_failure_warning(
                fail.publication,
                &fail.error,
                "existing local board writes",
            ));
            BoardWriteOutcome {
                value: output,
                event_id: None,
                checkpoints: Vec::new(),
                publication: fail.publication,
                binding,
                warnings,
                publish_error: Some(fail.error),
            }
        }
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
                let sync_need = if ws_lock.has_unpublished_local_state()? {
                    LocalSyncNeed::HasUnpublished
                } else {
                    LocalSyncNeed::UpToDate
                };
                return Ok(LocalAppendStep::NoOp {
                    output,
                    binding,
                    sync_need,
                });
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
            push_exchange_warnings(&mut warnings, ex.warnings, Code::Io);
            let event_confirmed = ex.binding.replica == appended.binding.replica
                && ex.state.projection().ancestry().contains(appended.event_id);
            let publication = if ex.publication == BoardPublication::Confirmed && !event_confirmed {
                warnings.push(BoardWriteWarning {
                    code: Code::SyncConflict,
                    message: format!(
                        "event {} was appended on replica {}, which was concurrently rekeyed to {} before publish; it may have been re-emitted under a new id or quarantined",
                        appended.event_id, appended.binding.replica, ex.binding.replica
                    ),
                });
                BoardPublication::Unknown
            } else {
                ex.publication
            };
            BoardWriteOutcome {
                value: output,
                event_id: Some(appended.event_id),
                checkpoints: appended.checkpoints,
                publication,
                binding: ex.binding,
                warnings,
                publish_error: None,
            }
        }
        Err(fail) => {
            push_exchange_warnings(&mut warnings, fail.warnings, fail.error.code());
            warnings.push(format_exchange_failure_warning(
                fail.publication,
                &fail.error,
                "saved locally",
            ));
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

fn push_exchange_warnings(out: &mut Vec<BoardWriteWarning>, messages: Vec<String>, code: Code) {
    for message in messages {
        out.push(BoardWriteWarning { code, message });
    }
}

#[cfg(test)]
pub(super) fn publish_after_append_for_test<T>(
    store: &BoardStore,
    appended_event_id: EventId,
    appended_binding: BoardBinding,
    output: T,
) -> BoardWriteOutcome<T> {
    publish_after_append(
        store,
        PublishRequest {
            mode: BoardWriteMode::Online,
            effective_deadline: Deadline::Never,
            seeded: None,
            pull_fallback_error: None,
        },
        output,
        AppendedMeta {
            event_id: appended_event_id,
            checkpoints: Vec::new(),
            binding: appended_binding,
        },
        Vec::new(),
    )
}

fn format_exchange_failure_warning(
    publication: BoardPublication,
    error: &Error,
    prefix: &str,
) -> BoardWriteWarning {
    let message = match publication {
        BoardPublication::Confirmed => {
            format!("published to remote, but post-push follow-up failed: {error}")
        }
        BoardPublication::Unconfirmed => {
            format!("{prefix} (publication: unconfirmed); run `bead board sync`: {error}")
        }
        BoardPublication::Unknown => {
            format!("{prefix} (publication: unknown); run `bead board sync`: {error}")
        }
    };
    BoardWriteWarning {
        code: error.code(),
        message,
    }
}
