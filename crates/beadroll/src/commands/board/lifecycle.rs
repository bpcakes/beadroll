use beadroll_core::board::{BoardOp, BoardProjection, RetractState, ThreadStatus};
use beadroll_core::code::Code;
use beadroll_core::id::EventId;
use beadroll_core::json::{Fields, Value};
use beadroll_store::ForceMode;
use beadroll_sync::{BoardTxPlan, plan_thread_status};

use super::write::{
    ensure_unretracted_root, execute_board_write, resolve_message_in_tx, resolve_thread_in_tx,
    write_warnings,
};
use super::{
    BoardCommandOutput, BoardContext, RetractAction, RetractArgs, StatusTransitionArgs,
    publication_name,
};
use crate::commands::{Failure, Line, Reply, Tone};

pub(crate) fn resolve(
    ctx: &BoardContext,
    args: StatusTransitionArgs,
) -> Result<BoardCommandOutput, Failure> {
    transition_status(ctx, args, ThreadStatus::Resolved, "Resolved")
}

pub(crate) fn reopen(
    ctx: &BoardContext,
    args: StatusTransitionArgs,
) -> Result<BoardCommandOutput, Failure> {
    transition_status(ctx, args, ThreadStatus::Open, "Reopened")
}

pub(crate) fn archive(
    ctx: &BoardContext,
    args: StatusTransitionArgs,
) -> Result<BoardCommandOutput, Failure> {
    transition_status(ctx, args, ThreadStatus::Archived, "Archived")
}

fn transition_status(
    ctx: &BoardContext,
    args: StatusTransitionArgs,
    target_status: ThreadStatus,
    verb: &'static str,
) -> Result<BoardCommandOutput, Failure> {
    let executed = execute_board_write(
        ctx,
        args.board.as_deref(),
        args.as_handle.as_deref(),
        args.write_mode,
        |proj, binding, _| {
            let prefix = binding.prefix.as_str();
            let thread_uid = resolve_thread_in_tx(proj, prefix, &args.thread_id)?;
            ensure_unretracted_root(proj, prefix, thread_uid)?;
            let thread_short = proj
                .thread_short_id(prefix, thread_uid)
                .unwrap_or_else(|| thread_uid.to_string());
            match plan_thread_status(proj, thread_uid, target_status, args.reason.clone())
                .map_err(Failure::from)?
            {
                Some(op) => Ok(BoardTxPlan::Emit {
                    op,
                    output: (thread_uid, thread_short),
                }),
                None => Ok(BoardTxPlan::NoOp {
                    output: (thread_uid, thread_short),
                }),
            }
        },
    )?;

    let warnings = write_warnings(&executed.selected.alias, &executed.outcome);
    let changed = executed.outcome.event_id.is_some();
    let (thread_uid, thread_short) = executed.outcome.value;

    let mut fields = Fields::new()
        .with("board", executed.selected.alias.as_str())
        .with("thread_id", thread_short.as_str())
        .with("thread_uid", thread_uid.to_string())
        .with("status", target_status.as_str())
        .with("changed", changed)
        .with(
            "event_id",
            executed
                .outcome
                .event_id
                .map_or(Value::Null, |id| Value::from(id.to_string())),
        )
        .with(
            "publication",
            publication_name(executed.outcome.publication),
        );
    if changed && let Some(reason) = &args.reason {
        fields = fields.with("reason", reason.as_str());
    }

    let line = if changed {
        Line::toned(Tone::Done, "✓")
            .with(Tone::Plain, format!(" {verb} "))
            .with(Tone::Id, &thread_short)
    } else {
        Line::toned(
            Tone::Dim,
            format!(
                "Thread {thread_short} is already {}",
                target_status.as_str()
            ),
        )
    };
    Ok(BoardCommandOutput::with_warnings(
        Reply::new(fields.into_value(), vec![line]),
        warnings,
    ))
}

struct PlannedRetract {
    msg_uid: EventId,
    msg_short: String,
    thread_uid: EventId,
    thread_short: String,
    is_root: bool,
}

struct RetractPlanInput<'a> {
    msg_raw: &'a str,
    caller_name: &'a str,
    force: ForceMode,
    target_state: RetractState,
    reason: Option<String>,
}

fn plan_retract_in_tx(
    proj: &BoardProjection,
    prefix: &str,
    input: RetractPlanInput<'_>,
) -> Result<BoardTxPlan<PlannedRetract>, Failure> {
    let msg_uid = resolve_message_in_tx(proj, prefix, input.msg_raw)?;
    let Some(msg) = proj.message(msg_uid) else {
        return Err(Failure::new(
            Code::MessageNotFound,
            format!("message not found: {}", input.msg_raw),
        ));
    };
    let msg_short = proj
        .message_short_id(prefix, msg_uid)
        .unwrap_or_else(|| msg_uid.to_string());
    let thread_short = proj
        .thread_short_id(prefix, msg.thread_uid)
        .unwrap_or_else(|| msg.thread_uid.to_string());
    if msg.actor.name != input.caller_name && input.force == ForceMode::Safe {
        let action_verb = if input.target_state.is_retracted() {
            "retract"
        } else {
            "restore"
        };
        return Err(Failure::new(
            Code::Validation,
            format!(
                "message {msg_short} was authored by {:?}; pass `--force` to {action_verb} another handle's message (handles are unauthenticated)",
                msg.actor.name,
            ),
        ));
    }
    let planned = PlannedRetract {
        msg_uid,
        msg_short,
        thread_uid: msg.thread_uid,
        thread_short,
        is_root: msg.is_root(),
    };
    if msg.is_retracted() == input.target_state.is_retracted() {
        return Ok(BoardTxPlan::NoOp { output: planned });
    }
    Ok(BoardTxPlan::Emit {
        op: BoardOp::MessageRetract {
            message_uid: msg_uid,
            state: input.target_state,
            reason: input.reason,
        },
        output: planned,
    })
}

pub(crate) fn retract(
    ctx: &BoardContext,
    args: RetractArgs,
) -> Result<BoardCommandOutput, Failure> {
    let target_state = match args.action {
        RetractAction::Retract => RetractState::Retracted,
        RetractAction::Undo => RetractState::Active,
    };

    let executed = execute_board_write(
        ctx,
        args.board.as_deref(),
        args.as_handle.as_deref(),
        args.write_mode,
        |proj, binding, identity| {
            plan_retract_in_tx(
                proj,
                binding.prefix.as_str(),
                RetractPlanInput {
                    msg_raw: &args.message_id,
                    caller_name: &identity.actor.name,
                    force: args.force,
                    target_state,
                    reason: args.reason.clone(),
                },
            )
        },
    )?;

    let warnings = write_warnings(&executed.selected.alias, &executed.outcome);
    let changed = executed.outcome.event_id.is_some();
    let planned = executed.outcome.value;

    let mut fields = Fields::new()
        .with("board", executed.selected.alias.as_str())
        .with("id", planned.msg_short.as_str())
        .with("uid", planned.msg_uid.to_string())
        .with("thread_id", planned.thread_short.as_str())
        .with("thread_uid", planned.thread_uid.to_string())
        .with("is_root", planned.is_root)
        .with("retracted", target_state.is_retracted())
        .with("changed", changed)
        .with(
            "event_id",
            executed
                .outcome
                .event_id
                .map_or(Value::Null, |id| Value::from(id.to_string())),
        )
        .with(
            "publication",
            publication_name(executed.outcome.publication),
        );
    if changed && let Some(reason) = &args.reason {
        fields = fields.with("reason", reason.as_str());
    }

    let line = match (changed, target_state) {
        (true, RetractState::Retracted) => Line::toned(Tone::Done, "✓")
            .with(Tone::Plain, " Retracted ")
            .with(Tone::Id, &planned.msg_short),
        (true, RetractState::Active) => Line::toned(Tone::Done, "✓")
            .with(Tone::Plain, " Restored ")
            .with(Tone::Id, &planned.msg_short),
        (false, RetractState::Retracted) => Line::toned(
            Tone::Dim,
            format!("Message {} is already retracted", planned.msg_short),
        ),
        (false, RetractState::Active) => Line::toned(
            Tone::Dim,
            format!("Message {} is already active", planned.msg_short),
        ),
    };
    Ok(BoardCommandOutput::with_warnings(
        Reply::new(fields.into_value(), vec![line]),
        warnings,
    ))
}
