mod ack;
mod awaiting;
mod choice;
pub(super) mod guard;
pub(crate) use ack::ack;
pub(super) use ack::{RECEIPT, requires_decision};
pub(crate) use awaiting::update_awaiting;
pub(crate) use choice::{choose, review_choice};
pub(crate) use guard::reviewed_reply;

use std::ffi::OsStr;

use beadroll_core::board::{
    BoardOp, BoardProjection, EncodeError, is_valid_board_channel, validate_requested_handles,
};
use beadroll_core::code::Code;
use beadroll_core::id::{EventId, ReplicaId};
use beadroll_core::json::{Fields, Value};
use beadroll_git::{Deadline, redact_urls_in_text};
use beadroll_store::{BoardBinding, BoardIdentity, BoardIdentityMode};
use beadroll_sync::{
    BoardPublication, BoardTxPlan, BoardWriteMode, BoardWriteOutcome, BoardWriteTarget,
    BoardWriteWarning, BoardWriteWarningKind, plan_reply_await_delta, try_mutate_board,
};

use super::details::MessageView;
pub(super) use super::read::{
    resolve_message_id_or_fail as resolve_message_in_tx,
    resolve_thread_id_or_fail as resolve_thread_in_tx,
};
use super::{
    BoardCommandOutput, BoardContext, BoardWarnings, PostArgs, ReplyArgs, SelectedBoard,
    derive_identity, display_message_id, display_thread_id, publication_name, select_board,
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
            BoardWriteTarget {
                store: &selected.store,
                alias: Some(&selected.alias),
            },
            &identity.actor,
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

struct PlannedReply {
    thread_uid: EventId,
    thread_short_id: String,
    reply_to: Option<(EventId, String)>,
    answered: Option<&'static [&'static str]>,
    added: Vec<String>,
    cleared: bool,
}

struct ReplyPlanInput<'a> {
    thread_raw: &'a str,
    reply_to_raw: Option<&'a str>,
    body: &'a str,
    actor_name: &'a str,
    await_mode: beadroll_sync::ReplyAwaitMode,
    extra_ask: &'a [String],
}

fn plan_reply_in_tx(
    proj: &BoardProjection,
    prefix: &str,
    input: ReplyPlanInput<'_>,
) -> Result<BoardTxPlan<PlannedReply>, Failure> {
    let thread_uid = resolve_thread_in_tx(proj, prefix, input.thread_raw)?;
    ensure_unretracted_root(proj, prefix, thread_uid)?;
    let thread_short_id = display_thread_id(proj, prefix, thread_uid);
    let reply_to = match input.reply_to_raw {
        Some(raw) => {
            let msg_uid = resolve_message_in_tx(proj, prefix, raw)?;
            let Some(msg) = proj.message(msg_uid) else {
                return Err(Failure::new(
                    Code::MessageNotFound,
                    format!("message not found: {raw}"),
                ));
            };
            if msg.thread_uid != thread_uid {
                return Err(Failure::new(
                    Code::Validation,
                    format!("message {raw} does not belong to thread {thread_short_id}"),
                ));
            }
            let msg_short = display_message_id(proj, prefix, msg_uid);
            Some((msg_uid, msg_short))
        }
        None => None,
    };
    let delta = plan_reply_await_delta(
        proj,
        thread_uid,
        input.actor_name,
        input.await_mode,
        input.extra_ask,
    )
    .map_err(Failure::from)?;
    let planned = PlannedReply {
        thread_uid,
        thread_short_id,
        reply_to: reply_to.clone(),
        answered: delta.await_answer.map(|k| k.as_wire_slice()),
        added: delta.await_add.clone(),
        cleared: delta.await_clear.is_clear(),
    };
    Ok(BoardTxPlan::Emit {
        op: BoardOp::MessageAdd {
            thread_uid,
            body: input.body.to_owned(),
            reply_to: reply_to.map(|(uid, _)| uid),
            await_delta: delta,
        },
        output: planned,
    })
}

pub(crate) fn reply(ctx: &BoardContext, args: ReplyArgs) -> Result<BoardCommandOutput, Failure> {
    let extra_ask = validate_ask_handles(&args.ask, "--ask")?;
    let executed = execute_board_write(
        ctx,
        args.board.as_deref(),
        args.as_handle.as_deref(),
        args.write_mode,
        |proj, binding, identity, _| {
            plan_reply_in_tx(
                proj,
                binding.prefix.as_str(),
                ReplyPlanInput {
                    thread_raw: &args.thread_id,
                    reply_to_raw: args.reply_to.as_deref(),
                    body: &args.body,
                    actor_name: &identity.actor.name,
                    await_mode: args.await_mode,
                    extra_ask: &extra_ask,
                },
            )
        },
    )?;

    finish_reply(executed, |fields| {
        MessageView::full(&args.body).with_fields(fields)
    })
}

fn finish_reply(
    executed: ExecutedBoardWrite<PlannedReply>,
    attach: impl FnOnce(Fields) -> Fields,
) -> Result<BoardCommandOutput, Failure> {
    let (fields, line) = emitted_message(&executed.outcome)?;
    let warnings = executed.warnings();
    let planned = executed.outcome.value;

    let answered_vals: Vec<Value> = planned
        .answered
        .unwrap_or(&[])
        .iter()
        .copied()
        .map(Value::from)
        .collect();
    let mut fields = fields
        .with("thread_id", planned.thread_short_id.as_str())
        .with("thread_uid", planned.thread_uid.to_string())
        .with("board", executed.selected.alias.as_str())
        .with("author", executed.identity.actor.name.as_str())
        .with("await_answered", answered_vals)
        .with("await_added", planned.added)
        .with("await_cleared", planned.cleared)
        .with(
            "publication",
            publication_name(executed.outcome.publication),
        );
    if let Some((rt_uid, rt_id)) = planned.reply_to {
        fields = fields
            .with("reply_to", rt_id)
            .with("reply_to_uid", rt_uid.to_string());
    }
    let mut output = message_reply(attach(fields), line, warnings);
    output.reply_publication = Some(executed.outcome.publication);
    Ok(output)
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
