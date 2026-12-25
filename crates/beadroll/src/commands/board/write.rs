mod ack;
mod awaiting;
mod choice;
pub(super) mod guard;
mod reply;
pub(crate) use ack::ack;
pub(super) use ack::{RECEIPT, requires_decision};
pub(crate) use awaiting::update_awaiting;
pub(crate) use choice::{choose, review_choice};
pub(crate) use guard::reviewed_reply;
pub(crate) use reply::reply;
use reply::{ReplyPlanInput, finish_reply, plan_reply_in_tx, refuse_unread};

use std::ffi::OsStr;

use beadroll_core::board::{
    BoardOp, BoardProjection, EncodeError, is_valid_board_channel, validate_requested_handles,
};
use beadroll_core::code::Code;
use beadroll_core::id::{EventId, ReplicaId};
use beadroll_core::json::Fields;
use beadroll_git::{Deadline, redact_urls_in_text};
use beadroll_store::{BoardBinding, BoardIdentity, BoardIdentityMode};
use beadroll_sync::{
    BoardPublication, BoardTxPlan, BoardWriteMode, BoardWriteOutcome, BoardWriteWarning,
    BoardWriteWarningKind, try_mutate_board,
};

use super::details::MessageView;
pub(super) use super::read::{
    resolve_message_id_or_fail as resolve_message_in_tx,
    resolve_thread_id_or_fail as resolve_thread_in_tx,
};
use super::{
    BoardCommandOutput, BoardContext, BoardWarnings, PostArgs, SelectedBoard, derive_identity,
    display_thread_id, publication_name, select_board,
};
use crate::commands::{Failure, Line, Reply, Tone};

#[derive(Clone, Copy, PartialEq, Eq)]
enum WriteChange {
    Emitted,
    NoOp,
}

pub(super) struct ExecutedBoardWrite<T> {
    pub(super) selected: SelectedBoard,
    pub(super) identity: BoardIdentity,
    pub(super) outcome: BoardWriteOutcome<T>,
}

pub(crate) fn validate_ask_handles(
    raw: &[String],
    flag_label: &str,
) -> Result<Vec<String>, Failure> {
    validate_requested_handles(raw).map_err(|error| {
        let message = match error {
            EncodeError::InvalidHandle(handle) if handle == "all" => format!(
                "{flag_label} cannot use reserved handle \"all\" (use @all in the message body for broadcast mentions)"
            ),
            EncodeError::InvalidHandle(handle) => format!(
                "invalid board handle {handle:?} for {flag_label}; use lowercase [a-z0-9._-] (max 64 bytes, not \"all\")"
            ),
            other => other.to_string(),
        };
        Failure::new(Code::Validation, message)
    })
}

pub(super) fn ensure_unretracted_root(
    projection: &BoardProjection,
    prefix: &str,
    thread_uid: EventId,
) -> Result<(), Failure> {
    if projection.root_retracted(thread_uid) {
        let short_id = display_thread_id(projection, prefix, thread_uid);
        return Err(Failure::new(
            Code::Validation,
            format!(
                "thread {short_id} has a retracted root message; run `bead board retract {short_id} --undo` first"
            ),
        ));
    }
    Ok(())
}

enum WriteFailure {
    ReplicaChanged(ReplicaId),
    Command(Failure),
}

impl From<beadroll_sync::Error> for WriteFailure {
    fn from(error: beadroll_sync::Error) -> Self {
        Self::Command(error.into())
    }
}

/// If a concurrent rekey changes the store replica, re-derive identity outside
/// `ws.lock` and retry once before appending.
pub(super) fn execute_board_write<T>(
    ctx: &BoardContext,
    board_flag: Option<&str>,
    as_handle: Option<&OsStr>,
    mode: BoardWriteMode,
    mut build: impl FnMut(
        &BoardProjection,
        &BoardBinding,
        &BoardIdentity,
        &SelectedBoard,
    ) -> Result<BoardTxPlan<T>, Failure>,
) -> Result<ExecutedBoardWrite<T>, Failure> {
    let selected = select_board(ctx, board_flag)?;
    let mut replica = selected.store.read_verified_binding()?.replica;
    for _ in 0..2 {
        let identity =
            derive_identity(ctx, &selected, replica, as_handle, BoardIdentityMode::Write)?;
        let result = try_mutate_board(
            &selected.store,
            identity.event_actor(),
            mode,
            Deadline::Never,
            |proj, binding| {
                if binding.replica != replica {
                    return Err(WriteFailure::ReplicaChanged(binding.replica));
                }
                build(proj, binding, &identity, &selected).map_err(WriteFailure::Command)
            },
        );
        match result {
            Ok(outcome) => {
                return Ok(ExecutedBoardWrite {
                    selected,
                    identity,
                    outcome,
                });
            }
            Err(WriteFailure::ReplicaChanged(new_replica)) => replica = new_replica,
            Err(WriteFailure::Command(error)) => return Err(error),
        }
    }

    Err(Failure::new(
        Code::SyncConflict,
        "board replica changed concurrently while preparing write; retry the command",
    ))
}

impl<T> ExecutedBoardWrite<T> {
    pub(super) fn warnings(&self) -> BoardWarnings {
        let alias = &self.selected.alias;
        let outcome = &self.outcome;
        let change = if outcome.event_id.is_some() {
            WriteChange::Emitted
        } else {
            WriteChange::NoOp
        };

        let messages = warning_messages(alias, change, outcome.publication, &outcome.warnings);
        if messages.is_empty() {
            return BoardWarnings::Failures(Vec::new());
        }

        let code = outcome
            .publish_error
            .as_ref()
            .map(beadroll_sync::Error::code)
            .or_else(|| outcome.warnings.first().map(|w| w.code));
        let message = messages.join("; ");
        match code {
            Some(code) => BoardWarnings::Failures(vec![Failure::new(code, message)]),
            None => BoardWarnings::Unpublished(message),
        }
    }
}

fn warning_messages(
    alias: &str,
    change: WriteChange,
    publication: BoardPublication,
    warnings: &[BoardWriteWarning],
) -> Vec<String> {
    use BoardWriteWarningKind::{Detail, ExchangeFailed, InterruptedBeforePublish, PullFailed};

    let sync = format!("run `bead board sync --board {alias}`");
    let pub_name = publication_name(publication);
    let mut messages = Vec::new();
    for warning in warnings {
        let detail = redact_urls_in_text(&warning.message);
        let message = match warning.kind {
            Detail => detail,
            PullFailed => match change {
                WriteChange::Emitted => {
                    format!("could not pull before writing ({detail}); saved locally — {sync}")
                }
                WriteChange::NoOp => {
                    format!("could not pull before checking board state ({detail}); {sync}")
                }
            },
            InterruptedBeforePublish => format!(
                "saved locally before publish started, but operation was interrupted ({detail}); {sync}"
            ),
            ExchangeFailed if publication == BoardPublication::Confirmed => {
                format!("published to remote, but post-push follow-up failed: {detail}")
            }
            ExchangeFailed => {
                let prefix = match change {
                    WriteChange::Emitted => "saved locally",
                    WriteChange::NoOp => "existing local board writes",
                };
                format!("{prefix} (publication: {pub_name}); {sync}: {detail}")
            }
        };
        if !messages.contains(&message) {
            messages.push(message);
        }
    }
    if publication != BoardPublication::Confirmed && warnings.iter().all(|w| w.kind == Detail) {
        let prefix = match change {
            WriteChange::Emitted => "saved locally",
            WriteChange::NoOp => "no change written; board has unpublished local state",
        };
        messages.push(format!("{prefix} (publication: {pub_name}); {sync}"));
    }
    messages
}

fn emitted_message<T>(outcome: &BoardWriteOutcome<T>) -> Result<(Fields, Line), Failure> {
    let event_id = outcome
        .event_id
        .ok_or_else(|| Failure::new(Code::Validation, "board write produced no event id"))?;
    let id = outcome
        .short_id
        .clone()
        .unwrap_or_else(|| event_id.to_string());
    let fields = Fields::new()
        .with("id", id.as_str())
        .with("uid", event_id.to_string());
    Ok((fields, Line::toned(Tone::Plain, id)))
}

fn message_reply(fields: Fields, line: Line, warnings: BoardWarnings) -> BoardCommandOutput {
    BoardCommandOutput::with_notices(
        Reply::new(fields.into_value(), vec![line]).first_line_alone(),
        warnings,
    )
}

pub(crate) fn validate_post_channel(channel: &str) -> Result<(), Failure> {
    if !is_valid_board_channel(channel) {
        return Err(Failure::new(
            Code::InvalidChannel,
            format!(
                "invalid board channel {:?}; use lowercase [a-z0-9._-] segments separated by / (no leading #)",
                channel
            ),
        ));
    }
    Ok(())
}

pub(crate) fn post(ctx: &BoardContext, args: PostArgs) -> Result<BoardCommandOutput, Failure> {
    validate_post_channel(&args.channel)?;
    let awaiting = validate_ask_handles(&args.ask, "--ask")?;
    let channel = args.channel;
    let kind = args.kind;
    let body = args.body;

    let executed = execute_board_write(
        ctx,
        args.board.as_deref(),
        args.as_handle.as_deref(),
        args.write_mode,
        |_, _, _, _| {
            Ok(BoardTxPlan::Emit {
                op: BoardOp::ThreadOpen {
                    channel: channel.clone(),
                    body: body.clone(),
                    kind: kind.clone(),
                    awaiting: awaiting.clone(),
                },
                output: (),
            })
        },
    )?;

    let (fields, line) = emitted_message(&executed.outcome)?;
    let warnings = executed.warnings();

    let fields = fields
        .with("board", executed.selected.alias.as_str())
        .with("channel", channel.as_str())
        .with("kind", kind.as_str())
        .with("awaiting", awaiting)
        .with("author", executed.identity.actor.name.as_str())
        .with(
            "publication",
            publication_name(executed.outcome.publication),
        );
    let checkpoints = executed
        .outcome
        .checkpoints
        .iter()
        .map(ToString::to_string)
        .collect();
    let fields = fields.with_non_empty("checkpoints", checkpoints);
    Ok(message_reply(
        MessageView::full(&body).with_fields(fields),
        line,
        warnings,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exchange_errors_get_one_alias_specific_hint_unless_publication_was_confirmed() {
        let warning = BoardWriteWarning {
            code: Code::RemoteRefused,
            kind: BoardWriteWarningKind::ExchangeFailed,
            message: "remote says run `bead board sync`".to_owned(),
        };
        for (publication, expected) in [
            (
                BoardPublication::Unconfirmed,
                "existing local board writes (publication: unconfirmed); run `bead board sync --board team`: remote says run `bead board sync`",
            ),
            (
                BoardPublication::Unknown,
                "existing local board writes (publication: unknown); run `bead board sync --board team`: remote says run `bead board sync`",
            ),
            (
                BoardPublication::Confirmed,
                "published to remote, but post-push follow-up failed: remote says run `bead board sync`",
            ),
        ] {
            let messages = warning_messages(
                "team",
                WriteChange::NoOp,
                publication,
                std::slice::from_ref(&warning),
            );
            assert_eq!(messages, [expected]);
        }
    }

    #[test]
    fn remote_text_cannot_supply_or_rewrite_the_board_recovery_hint() {
        let detail = "remote reports run `bead board sync` or bead board sync --board team at https://bob:private@example.org/x";
        let warning = BoardWriteWarning {
            kind: BoardWriteWarningKind::Detail,
            code: Code::RemoteRefused,
            message: detail.to_owned(),
        };
        let messages = warning_messages(
            "team",
            WriteChange::Emitted,
            BoardPublication::Unconfirmed,
            &[warning],
        );
        assert_eq!(messages[0], redact_urls_in_text(detail));
        assert!(!messages[0].contains("private"));
        assert_eq!(
            messages[1..],
            ["saved locally (publication: unconfirmed); run `bead board sync --board team`"]
        );
    }
}
