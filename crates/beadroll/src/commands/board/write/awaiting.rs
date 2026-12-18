use beadroll_core::board::{BoardOp, ClearAwaiting, ThreadAwaitDelta};
use beadroll_core::code::Code;
use beadroll_core::json::{Fields, Value};
use beadroll_sync::{BoardTxPlan, plan_ask_await_delta};

use super::super::{
    AskAction, AskArgs, BoardCommandOutput, BoardContext, EscalateArgs, publication_name,
};
use super::{
    ensure_unretracted_root, execute_board_write, resolve_thread_in_tx, validate_ask_handles,
    write_warnings,
};
use crate::commands::{Failure, Line, Reply, Tone};

pub(crate) fn ask(ctx: &BoardContext, args: AskArgs) -> Result<BoardCommandOutput, Failure> {
    let action = match args.action {
        AskAction::Clear => AskAction::Clear,
        AskAction::Set(handles) => AskAction::Set(validate_ask_handles(&handles, "HANDLE")?),
    };

    let executed = execute_board_write(
        ctx,
        args.board.as_deref(),
        args.as_handle.as_deref(),
        args.write_mode,
        |proj, binding, identity| {
            let prefix = binding.prefix.as_str();
            let thread_uid = resolve_thread_in_tx(proj, prefix, &args.thread_id)?;
            ensure_unretracted_root(proj, prefix, thread_uid)?;
            let Some(thread) = proj.thread(thread_uid) else {
                return Err(Failure::new(
                    Code::ThreadNotFound,
                    format!("thread not found: {}", args.thread_id),
                ));
            };
            let thread_short = proj
                .thread_short_id(prefix, thread_uid)
                .unwrap_or_else(|| thread_uid.to_string());
            match &action {
                AskAction::Clear => {
                    // Only treat clear as a NoOp when no prior awaiting op exists on the thread;
                    // if a retractable reply cleared an earlier ask, emit a durable standalone clear
                    // so retracting that reply cannot resurrect the earlier request.
                    if thread.await_ops.is_empty() {
                        return Ok(BoardTxPlan::NoOp {
                            output: (thread_uid, thread_short),
                        });
                    }
                    let delta = ThreadAwaitDelta {
                        await_replace: None,
                        await_add: Vec::new(),
                        await_clear: ClearAwaiting::Clear,
                        kind: None,
                    };
                    Ok(BoardTxPlan::Emit {
                        op: BoardOp::ThreadAwait { thread_uid, delta },
                        output: (thread_uid, thread_short),
                    })
                }
                AskAction::Set(handles) => {
                    let delta =
                        plan_ask_await_delta(proj, thread_uid, &identity.actor.name, handles)
                            .map_err(Failure::from)?;
                    Ok(BoardTxPlan::Emit {
                        op: BoardOp::ThreadAwait { thread_uid, delta },
                        output: (thread_uid, thread_short),
                    })
                }
            }
        },
    )?;

    let warnings = write_warnings(&executed.selected.alias, &executed.outcome);
    let changed = executed.outcome.event_id.is_some();
    let (thread_uid, thread_short) = executed.outcome.value;
    let requested = match &action {
        AskAction::Set(handles) => handles.clone(),
        AskAction::Clear => Vec::new(),
    };

    let fields = Fields::new()
        .with("board", executed.selected.alias.as_str())
        .with("thread_id", thread_short.as_str())
        .with("thread_uid", thread_uid.to_string())
        .with("changed", changed)
        .with(
            "event_id",
            executed
                .outcome
                .event_id
                .map_or(Value::Null, |id| Value::from(id.to_string())),
        )
        .with("cleared", matches!(action, AskAction::Clear))
        .with("awaiting", requested)
        .with(
            "publication",
            publication_name(executed.outcome.publication),
        )
        .into_value();

    let line = match (&action, changed) {
        (AskAction::Clear, true) => Line::toned(Tone::Done, "✓")
            .with(Tone::Plain, " Cleared awaiting on ")
            .with(Tone::Id, &thread_short),
        (AskAction::Clear, false) => Line::toned(
            Tone::Dim,
            format!("Thread {thread_short} has no awaiting handles"),
        ),
        (AskAction::Set(handles), _) => Line::toned(Tone::Done, "✓")
            .with(Tone::Plain, " Set awaiting on ")
            .with(Tone::Id, &thread_short)
            .with(Tone::Who, format!(": {}", handles.join(", "))),
    };
    Ok(BoardCommandOutput::with_warnings(
        Reply::new(fields, vec![line]),
        warnings,
    ))
}

pub(crate) fn escalate(
    ctx: &BoardContext,
    args: EscalateArgs,
) -> Result<BoardCommandOutput, Failure> {
    let kind = args.kind;
    let executed = execute_board_write(
        ctx,
        args.board.as_deref(),
        args.as_handle.as_deref(),
        args.write_mode,
        |proj, binding, _| {
            let prefix = binding.prefix.as_str();
            let thread_uid = resolve_thread_in_tx(proj, prefix, &args.thread_id)?;
            ensure_unretracted_root(proj, prefix, thread_uid)?;
            let Some(thread) = proj.thread(thread_uid) else {
                return Err(Failure::new(
                    Code::ThreadNotFound,
                    format!("thread not found: {}", args.thread_id),
                ));
            };
            let thread_short = proj
                .thread_short_id(prefix, thread_uid)
                .unwrap_or_else(|| thread_uid.to_string());
            if thread.kind_heads.len() == 1 && thread.kind() == kind {
                return Ok(BoardTxPlan::NoOp {
                    output: (thread_uid, thread_short),
                });
            }
            let delta = ThreadAwaitDelta {
                await_replace: None,
                await_add: Vec::new(),
                await_clear: ClearAwaiting::Keep,
                kind: Some(kind.clone()),
            };
            Ok(BoardTxPlan::Emit {
                op: BoardOp::ThreadAwait { thread_uid, delta },
                output: (thread_uid, thread_short),
            })
        },
    )?;

    let warnings = write_warnings(&executed.selected.alias, &executed.outcome);
    let changed = executed.outcome.event_id.is_some();
    let (thread_uid, thread_short) = executed.outcome.value;
    let fields = Fields::new()
        .with("board", executed.selected.alias.as_str())
        .with("thread_id", thread_short.as_str())
        .with("thread_uid", thread_uid.to_string())
        .with("changed", changed)
        .with(
            "event_id",
            executed
                .outcome
                .event_id
                .map_or(Value::Null, |id| Value::from(id.to_string())),
        )
        .with("kind", kind.as_str())
        .with(
            "publication",
            publication_name(executed.outcome.publication),
        )
        .into_value();
    let line = if changed {
        Line::toned(Tone::Done, "✓")
            .with(Tone::Plain, " Escalated ")
            .with(Tone::Id, &thread_short)
            .with(Tone::Warning, format!(" to {kind}"))
    } else {
        Line::toned(
            Tone::Dim,
            format!("Thread {thread_short} is already {kind}"),
        )
    };
    Ok(BoardCommandOutput::with_warnings(
        Reply::new(fields, vec![line]),
        warnings,
    ))
}
