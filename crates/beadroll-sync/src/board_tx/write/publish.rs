use beadroll_core::board::choice::ChoiceReport;
use beadroll_core::code::Code;
use beadroll_core::id::EventId;
use beadroll_git::Deadline;
use beadroll_store::{BoardBinding, BoardStore};

use super::super::BoardStateValidator;
use super::{
    AppendedMeta, BoardWriteMode, BoardWriteOutcome, BoardWriteWarning, BoardWriteWarningKind,
    LocalSyncNeed, PublishRequest,
};
use crate::board_sync::{
    BoardExchangeFailure, BoardExchangeOutcome, BoardPublication, SeededTip,
    exchange_board_observed,
};
use crate::error::Error;
use crate::tx::BoardValidated;

fn exchange(
    store: &BoardStore,
    seeded: Option<SeededTip>,
    deadline: Deadline,
    observe: impl FnMut(&BoardBinding, Option<&BoardValidated>),
) -> Result<BoardExchangeOutcome<BoardValidated>, Box<BoardExchangeFailure>> {
    exchange_board_observed(
        store,
        &mut BoardStateValidator::new(),
        seeded,
        deadline,
        observe,
    )
}

pub(super) fn finish_noop<T>(
    store: &BoardStore,
    req: PublishRequest,
    output: T,
    binding: BoardBinding,
    sync_need: LocalSyncNeed,
) -> BoardWriteOutcome<T> {
    let mut outcome = BoardWriteOutcome {
        value: output,
        synced_choice: None,
        event_id: None,
        short_id: None,
        checkpoints: Vec::new(),
        publication: BoardPublication::Unconfirmed,
        binding,
        warnings: Vec::new(),
        publish_error: None,
    };
    if let Some(err) = req.pull_fallback_error {
        outcome.warnings.push(BoardWriteWarning::failure(
            BoardWriteWarningKind::PullFailed,
            &err,
        ));
        outcome.publish_error = Some(err);
        return outcome;
    }
    if sync_need == LocalSyncNeed::UpToDate {
        outcome.publication = BoardPublication::Confirmed;
        return outcome;
    }
    if req.mode == BoardWriteMode::Offline {
        return outcome;
    }
    // A prior offline write may still need publishing even when this command was a no-op.
    match exchange(store, req.seeded, req.effective_deadline, |_, _| {}) {
        Ok(ex) => {
            push_exchange_warnings(&mut outcome.warnings, ex.warnings, Code::Io);
            outcome.publication = ex.publication;
            outcome.binding = ex.binding;
        }
        Err(fail) => {
            push_exchange_warnings(&mut outcome.warnings, fail.warnings, fail.error.code());
            outcome.warnings.push(BoardWriteWarning::failure(
                BoardWriteWarningKind::ExchangeFailed,
                &fail.error,
            ));
            outcome.publication = fail.publication;
            if let Some(binding) = fail.binding {
                outcome.binding = binding;
            }
            outcome.publish_error = Some(fail.error);
        }
    }
    outcome
}

fn unconfirmed_append_outcome<T>(
    output: T,
    appended: AppendedMeta,
    warnings: Vec<BoardWriteWarning>,
    publish_error: Option<Error>,
) -> BoardWriteOutcome<T> {
    BoardWriteOutcome {
        value: output,
        synced_choice: None,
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
        return unconfirmed_append_outcome(output, appended, warnings, None);
    }
    if let Some(pull_err) = pull_fallback_error {
        return unconfirmed_append_outcome(output, appended, warnings, Some(pull_err));
    }
    if let Err(interrupted) = store.workspace().settings.git.check() {
        let err: Error = interrupted.into();
        warnings.push(BoardWriteWarning::failure(
            BoardWriteWarningKind::InterruptedBeforePublish,
            &err,
        ));
        return unconfirmed_append_outcome(output, appended, warnings, Some(err));
    }

    if mode == BoardWriteMode::RequirePull {
        store
            .workspace()
            .settings
            .failpoints
            .hit("board.before-required-exchange");
    }
    let mut synced_choice = None;
    let exchanged = exchange(store, seeded, effective_deadline, |binding, state| {
        synced_choice = state
            .filter(|_| {
                mode == BoardWriteMode::RequirePull && binding.replica == appended.binding.replica
            })
            .and_then(|state| observed_choice(state, appended.event_id));
    });
    match exchanged {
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
                synced_choice,
                event_id: Some(appended.event_id),
                short_id: synced_short_id,
                checkpoints: appended.checkpoints,
                publication,
                binding: ex.binding,
                warnings,
                publish_error: None,
            }
        }
        Err(fail) => failed_publish_outcome(output, appended, warnings, *fail, synced_choice),
    }
}

fn observed_choice(state: &BoardValidated, id: EventId) -> Option<ChoiceReport> {
    let projection = state.projection();
    let message = projection.message(id)?;
    message.reply_to?;
    if message.is_retracted() {
        return Some(ChoiceReport::Unavailable);
    }
    let thread = projection.thread(message.thread_uid)?;
    projection.choices(thread).remove(&id)
}

fn failed_publish_outcome<T>(
    output: T,
    appended: AppendedMeta,
    mut warnings: Vec<BoardWriteWarning>,
    fail: BoardExchangeFailure,
    synced_choice: Option<ChoiceReport>,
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
        synced_choice,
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
            short_id: None,
            checkpoints: Vec::new(),
            binding: appended_binding,
        },
        Vec::new(),
    )
}
