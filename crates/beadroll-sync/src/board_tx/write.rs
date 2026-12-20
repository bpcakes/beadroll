mod publish;

use std::sync::Arc;

use beadroll_core::board::{ActorMeta, BoardOp, BoardProjection};
use beadroll_core::code::Code;
use beadroll_core::id::EventId;
use beadroll_git::{Cancel, Deadline};
use beadroll_store::{
    BoardBinding, BoardRegistryLock, BoardStore, Fired, append_board_events_locked, uuid7,
};

#[cfg(test)]
pub(super) use publish::publish_after_append_for_test;

use super::batch::build_with_causes;
use super::{BoardStateValidator, checked_board_causes};
use crate::board_sync::{BoardPublication, SeededTip, pull_board};
use crate::error::Error;
use crate::tx::with_board_lock_deferred;
use publish::{finish_noop, publish_after_append};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BoardWriteMode {
    Online,
    RequirePull,
    Offline,
}

#[derive(Clone, Copy, Debug)]
pub struct BoardWriteTarget<'a> {
    pub store: &'a BoardStore,
    pub alias: Option<&'a str>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BoardTxPlan<T> {
    Emit { op: BoardOp, output: T },
    NoOp { output: T },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BoardWriteWarningKind {
    Detail,
    PullFailed,
    InterruptedBeforePublish,
    ExchangeFailed,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BoardWriteWarning {
    pub kind: BoardWriteWarningKind,
    pub code: Code,
    pub message: String,
}

impl BoardWriteWarning {
    fn failure(kind: BoardWriteWarningKind, error: &Error) -> Self {
        Self {
            kind,
            code: error.code(),
            message: error.to_string(),
        }
    }

    fn detail(code: Code, message: String) -> Self {
        Self {
            kind: BoardWriteWarningKind::Detail,
            code,
            message,
        }
    }
}

#[derive(Debug)]
pub struct BoardWriteOutcome<T> {
    pub value: T,
    pub synced_choice: Option<beadroll_core::board::choice::ChoiceReport>,
    pub event_id: Option<EventId>,
    pub short_id: Option<String>,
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
    pub short_id: Option<String>,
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
pub(super) enum LocalSyncNeed {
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
        short_id: Option<String>,
        checkpoints: Vec<EventId>,
        binding: BoardBinding,
        warnings: Vec<BoardWriteWarning>,
    },
}

pub(super) struct PublishRequest {
    pub(super) mode: BoardWriteMode,
    pub(super) effective_deadline: Deadline,
    pub(super) seeded: Option<SeededTip>,
    pub(super) pull_fallback_error: Option<Error>,
}

pub(super) struct AppendedMeta {
    pub(super) event_id: EventId,
    pub(super) short_id: Option<String>,
    pub(super) checkpoints: Vec<EventId>,
    pub(super) binding: BoardBinding,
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
        short_id: outcome.short_id,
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
    try_mutate_board(
        BoardWriteTarget { store, alias: None },
        actor,
        mode,
        lock_deadline,
        build,
    )
}

/// Preserve a caller's typed planning failure while converting transaction errors through `From`.
pub fn try_mutate_board<T, E: From<Error>>(
    target: BoardWriteTarget<'_>,
    actor: &ActorMeta,
    mode: BoardWriteMode,
    lock_deadline: Deadline,
    build: impl FnOnce(&BoardProjection, &BoardBinding) -> Result<BoardTxPlan<T>, E>,
) -> Result<BoardWriteOutcome<T>, E> {
    let store = target.store;
    let git_env = &store.workspace().settings.git;
    git_env.check().map_err(Error::from)?;
    let effective_deadline = lock_deadline.min(git_env.deadline());
    let cancel = git_env.cancellation().map(Arc::as_ref);

    let (seeded, pull_fallback_error) = pre_write_pull(store, mode, effective_deadline)?;

    git_env.check().map_err(Error::from)?;
    // A guarded write must keep its selected handle and board through the append.
    let registry = (mode == BoardWriteMode::RequirePull)
        .then(|| {
            BoardRegistryLock::acquire(&store.workspace().settings, effective_deadline, cancel)
        })
        .transpose()
        .map_err(Error::from)?;
    let required_pull = match mode {
        BoardWriteMode::RequirePull => seeded.as_ref(),
        BoardWriteMode::Online | BoardWriteMode::Offline => None,
    };
    let local_step = append_under_ws_lock(
        store,
        actor,
        effective_deadline,
        cancel,
        required_pull,
        build,
    )?;
    drop(registry);

    let mut warnings: Vec<BoardWriteWarning> = Vec::new();
    let (output, appended) = match local_step {
        LocalAppendStep::NoOp {
            output,
            binding,
            sync_need,
        } => {
            return Ok(finish_noop(
                target,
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
            short_id,
            checkpoints,
            binding,
            warnings: post_warnings,
        } => {
            if let Some(err) = &pull_fallback_error {
                warnings.push(BoardWriteWarning::failure(
                    BoardWriteWarningKind::PullFailed,
                    err,
                ));
            }
            warnings.extend(post_warnings);
            (
                output,
                AppendedMeta {
                    event_id,
                    short_id,
                    checkpoints,
                    binding,
                },
            )
        }
    };

    Ok(publish_after_append(
        target,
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
    if mode == BoardWriteMode::Offline {
        return Ok((None, None));
    }
    let mut pull_validator = BoardStateValidator::new();
    match pull_board(store, &mut pull_validator, effective_deadline) {
        Ok(pulled) => {
            if mode == BoardWriteMode::RequirePull {
                store
                    .workspace()
                    .settings
                    .failpoints
                    .hit("board.after-required-pull");
            }
            Ok((Some(pulled.seeded_tip()), None))
        }
        Err(err) if mode == BoardWriteMode::Online && is_pre_write_pull_fallback_inner(&err) => {
            Ok((None, Some(err)))
        }
        Err(err) => Err(err),
    }
}

fn append_under_ws_lock<T, E: From<Error>>(
    store: &BoardStore,
    actor: &ActorMeta,
    effective_deadline: Deadline,
    cancel: Option<&Cancel>,
    required_pull: Option<&SeededTip>,
    build: impl FnOnce(&BoardProjection, &BoardBinding) -> Result<BoardTxPlan<T>, E>,
) -> Result<LocalAppendStep<T>, E> {
    with_board_lock_deferred(store, effective_deadline, cancel, |ws_lock, deferred| {
        // A rebind can change the endpoint without changing the replica.
        if let Some(seed) = required_pull {
            seed.verify_binding(ws_lock.binding())?;
        }
        let proj_guard = deferred.board_projection_locked(ws_lock)?;
        let Some(projection) = proj_guard.as_ref() else {
            return Err(
                Error::Validation("missing board projection under ws.lock".to_owned()).into(),
            );
        };
        let binding = ws_lock.binding().clone();
        let causes = checked_board_causes(projection, binding.replica)?;

        let (op, output) = match build(projection, &binding)? {
            BoardTxPlan::NoOp { output } => {
                let sync_need = if ws_lock.has_unpublished_local_state().map_err(Error::from)? {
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

        let batch = build_with_causes(projection, binding.replica, causes, actor, op, || {
            uuid7(&ws_lock.workspace().settings.clock)
        })?;

        ws_lock
            .workspace()
            .settings
            .git
            .check()
            .map_err(Error::from)?;
        append_board_events_locked(ws_lock, &batch.lines).map_err(Error::from)?;

        // Durable commit point passed: preserve `batch.event_id` regardless of post-append errors.
        let mut post_warnings = Vec::new();
        drop(proj_guard);

        let mut short_id: Option<String> = None;
        if let Some(Fired::Error(code)) = ws_lock
            .workspace()
            .settings
            .failpoints
            .hit("board.after-append")
        {
            let err = Error::injected(code, "board.after-append");
            post_warnings.push(BoardWriteWarning::detail(
                err.code(),
                format!("saved locally, but post-append cache refresh was interrupted: {err}"),
            ));
        } else {
            match deferred.board_projection_locked_report(ws_lock) {
                Ok((refreshed, Some(cache_err))) => {
                    short_id = refreshed
                        .as_ref()
                        .and_then(|proj| proj.message_short_id(&binding.prefix, batch.event_id));
                    post_warnings.push(BoardWriteWarning::detail(
                        cache_err.code(),
                        format!(
                            "saved locally, but failed to update board-projection cache: {cache_err}"
                        ),
                    ));
                }
                Ok((refreshed, None)) => {
                    short_id = refreshed
                        .as_ref()
                        .and_then(|proj| proj.message_short_id(&binding.prefix, batch.event_id));
                }
                Err(refresh_err) => {
                    post_warnings.push(BoardWriteWarning::detail(
                        refresh_err.code(),
                        format!(
                            "saved locally, but failed to refresh board-projection cache: {refresh_err}"
                        ),
                    ));
                }
            }
        }

        Ok(LocalAppendStep::Appended {
            output,
            event_id: batch.event_id,
            short_id,
            checkpoints: batch.checkpoints,
            binding,
            warnings: post_warnings,
        })
    })
}
