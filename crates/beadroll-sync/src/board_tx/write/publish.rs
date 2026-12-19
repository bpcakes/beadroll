use beadroll_core::code::Code;
use beadroll_core::id::EventId;
use beadroll_git::Deadline;
use beadroll_store::BoardBinding;

use super::super::BoardStateValidator;
use super::{
    AppendedMeta, BoardWriteMode, BoardWriteOutcome, BoardWriteTarget, BoardWriteWarning,
    BoardWriteWarningKind, LocalSyncNeed, PublishRequest,
};
use crate::board_sync::{
    BoardExchangeFailure, BoardExchangeOutcome, BoardPublication, SeededTip, exchange_board_for,
};
use crate::error::Error;
use crate::tx::BoardValidated;

impl BoardWriteTarget<'_> {
    fn exchange(
        self,
        seeded: Option<SeededTip>,
        deadline: Deadline,
    ) -> Result<BoardExchangeOutcome<BoardValidated>, Box<BoardExchangeFailure>> {
        let mut validator = BoardStateValidator::for_alias(self.alias);
        exchange_board_for(self.store, self.alias, &mut validator, seeded, deadline)
    }
}

pub(super) fn finish_noop<T>(
    target: BoardWriteTarget<'_>,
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
        warnings.push(BoardWriteWarning::failure(
            BoardWriteWarningKind::PullFailed,
            &pull_err,
        ));
        return BoardWriteOutcome {
            value: output,
            event_id: None,
            short_id: None,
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
            short_id: None,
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
            short_id: None,
            checkpoints: Vec::new(),
            publication: BoardPublication::Unconfirmed,
            binding,
            warnings,
            publish_error: None,
        };
    }
    // Online no-op with unpublished local state (e.g., prior --offline write): run Exchange so
    // publication reflects actual remote state instead of claiming Confirmed prematurely.
    match target.exchange(seeded, effective_deadline) {
        Ok(ex) => {
            push_exchange_warnings(&mut warnings, ex.warnings, Code::Io);
            BoardWriteOutcome {
                value: output,
                event_id: None,
                short_id: None,
                checkpoints: Vec::new(),
                publication: ex.publication,
                binding: ex.binding,
                warnings,
                publish_error: None,
            }
        }
        Err(fail) => {
            push_exchange_warnings(&mut warnings, fail.warnings, fail.error.code());
            warnings.push(BoardWriteWarning::failure(
                BoardWriteWarningKind::ExchangeFailed,
                &fail.error,
            ));
            BoardWriteOutcome {
                value: output,
                event_id: None,
                short_id: None,
                checkpoints: Vec::new(),
                publication: fail.publication,
                binding: fail.binding.unwrap_or(binding),
                warnings,
                publish_error: Some(fail.error),
            }
        }
    }
}

fn unconfirmed_append_outcome<T>(
    output: T,
    appended: AppendedMeta,
    warnings: Vec<BoardWriteWarning>,
    publish_error: Option<Error>,
) -> BoardWriteOutcome<T> {
    BoardWriteOutcome {
        value: output,
        event_id: Some(appended.event_id),
        short_id: appended.short_id,
        checkpoints: appended.checkpoints,
        publication: BoardPublication::Unconfirmed,
        binding: appended.binding,
        warnings,
        publish_error,
    }
}

pub(super) fn publish_after_append<T>(
    target: BoardWriteTarget<'_>,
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
        return unconfirmed_append_outcome(output, appended, warnings, None);
    }
    if let Some(pull_err) = pull_fallback_error {
        return unconfirmed_append_outcome(output, appended, warnings, Some(pull_err));
    }
    if let Err(interrupted) = target.store.workspace().settings.git.check() {
        let err: Error = interrupted.into();
        warnings.push(BoardWriteWarning::failure(
            BoardWriteWarningKind::InterruptedBeforePublish,
            &err,
        ));
        return unconfirmed_append_outcome(output, appended, warnings, Some(err));
    }

    match target.exchange(seeded, effective_deadline) {
        Ok(ex) => {
            push_exchange_warnings(&mut warnings, ex.warnings, Code::Io);
            let same_replica = ex.binding.replica == appended.binding.replica;
            let event_placed = ex.state.projection().ancestry().contains(appended.event_id);
            let publication = if ex.publication == BoardPublication::Confirmed
                && (!same_replica || !event_placed)
            {
                if !same_replica {
                    push_concurrent_rekey_warning(
                        &mut warnings,
                        appended.event_id,
                        appended.binding.replica,
                        Some(ex.binding.replica),
                    );
                } else {
                    let event_id = appended.event_id;
                    let replica = appended.binding.replica;
                    warnings.push(BoardWriteWarning::detail(
                        Code::SyncConflict,
                        format!(
                            "event {event_id} was appended on replica {replica}, but is not placed in the synced board state; publication status is unknown"
                        ),
                    ));
                }
                BoardPublication::Unknown
            } else {
                ex.publication
            };
            let synced_short_id = ex
                .state
                .projection()
                .message_short_id(&ex.binding.prefix, appended.event_id)
                .or(appended.short_id);
            BoardWriteOutcome {
                value: output,
                event_id: Some(appended.event_id),
                short_id: synced_short_id,
                checkpoints: appended.checkpoints,
                publication,
                binding: ex.binding,
                warnings,
                publish_error: None,
            }
        }
        Err(fail) => failed_publish_outcome(output, appended, warnings, *fail),
    }
}

fn failed_publish_outcome<T>(
    output: T,
    appended: AppendedMeta,
    mut warnings: Vec<BoardWriteWarning>,
    fail: crate::board_sync::BoardExchangeFailure,
) -> BoardWriteOutcome<T> {
    push_exchange_warnings(&mut warnings, fail.warnings, fail.error.code());
    let same_replica = fail
        .binding
        .as_ref()
        .is_some_and(|b| b.replica == appended.binding.replica);
    let publication = if fail.publication == BoardPublication::Confirmed && !same_replica {
        push_concurrent_rekey_warning(
            &mut warnings,
            appended.event_id,
            appended.binding.replica,
            fail.binding.as_ref().map(|b| b.replica),
        );
        BoardPublication::Unknown
    } else {
        fail.publication
    };
    warnings.push(BoardWriteWarning::failure(
        BoardWriteWarningKind::ExchangeFailed,
        &fail.error,
    ));
    // Exchange may have merged colliding remote entities before failing; drop the pre-merge short
    // ID so callers fall back to the unambiguous full UUID rather than a potentially ambiguous ID.
    BoardWriteOutcome {
        value: output,
        event_id: Some(appended.event_id),
        short_id: None,
        checkpoints: appended.checkpoints,
        publication,
        binding: fail.binding.unwrap_or(appended.binding),
        warnings,
        publish_error: Some(fail.error),
    }
}

fn push_concurrent_rekey_warning(
    warnings: &mut Vec<BoardWriteWarning>,
    event_id: EventId,
    old_replica: beadroll_core::id::ReplicaId,
    new_replica: Option<beadroll_core::id::ReplicaId>,
) {
    let target = new_replica.map_or_else(
        || "another replica".to_owned(),
        |rep| rep.as_str().to_owned(),
    );
    warnings.push(BoardWriteWarning::detail(
        Code::SyncConflict,
        format!(
            "event {event_id} was appended on replica {old_replica}, which was concurrently rekeyed to {target} before publish; it may have been re-emitted under a new id or quarantined"
        ),
    ));
}

fn push_exchange_warnings(out: &mut Vec<BoardWriteWarning>, messages: Vec<String>, code: Code) {
    for message in messages {
        out.push(BoardWriteWarning::detail(code, message));
    }
}

#[cfg(test)]
pub(crate) fn publish_after_append_for_test<T>(
    store: &beadroll_store::BoardStore,
    appended_event_id: EventId,
    appended_binding: BoardBinding,
    output: T,
) -> BoardWriteOutcome<T> {
    publish_after_append(
        BoardWriteTarget { store, alias: None },
        PublishRequest {
            mode: BoardWriteMode::Online,
            effective_deadline: Deadline::Never,
            seeded: None,
            pull_fallback_error: None,
        },
        output,
        AppendedMeta {
            event_id: appended_event_id,
            short_id: None,
            checkpoints: Vec::new(),
            binding: appended_binding,
        },
        Vec::new(),
    )
}
