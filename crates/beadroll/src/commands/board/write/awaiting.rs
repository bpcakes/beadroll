use beadroll_core::board::{BoardOp, ClearAwaiting, ThreadAwaitDelta};
use beadroll_core::code::Code;
use beadroll_core::json::Fields;
use beadroll_sync::{BoardTxPlan, plan_ask_await_delta};

use super::super::{AwaitAction, AwaitArgs, BoardCommandOutput, BoardContext, publication_name};
use super::{
    ensure_unretracted_root, execute_board_write, resolve_thread_in_tx, validate_ask_handles,
    write_warnings,
};
use crate::commands::{Failure, Line, Reply, Tone};

pub(crate) fn update_awaiting(
    ctx: &BoardContext,
    args: AwaitArgs,
) -> Result<BoardCommandOutput, Failure> {
    let action = match args.action {
        AwaitAction::Set(handles) => AwaitAction::Set(validate_ask_handles(&handles, "HANDLE")?),
        action => action,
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
            let output = (thread_uid, thread_short);
            let delta = match &action {
                // Only skip a clear if there is no prior awaiting operation.
                // Retracting a reply can otherwise revive an earlier request.
                AwaitAction::Clear if thread.await_ops.is_empty() => {
                    return Ok(BoardTxPlan::NoOp { output });
                }
                AwaitAction::Clear => ThreadAwaitDelta {
                    await_clear: ClearAwaiting::Clear,
                    ..ThreadAwaitDelta::default()
                },
                AwaitAction::Set(handles) => {
                    plan_ask_await_delta(proj, thread_uid, &identity.actor.name, handles)
                        .map_err(Failure::from)?
                }
                AwaitAction::Escalate(kind)
                    if thread.kind_heads.len() == 1 && thread.kind() == kind =>
                {
                    return Ok(BoardTxPlan::NoOp { output });
                }
                AwaitAction::Escalate(kind) => ThreadAwaitDelta {
                    kind: Some(kind.clone()),
                    ..ThreadAwaitDelta::default()
                },
            };
            Ok(BoardTxPlan::Emit {
                op: BoardOp::ThreadAwait { thread_uid, delta },
                output,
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
            executed.outcome.event_id.map(|id| id.to_string()),
        );
    let line = match (&action, changed) {
        (AwaitAction::Clear, true) => Line::toned(Tone::Done, "✓")
            .with(Tone::Plain, " Cleared awaiting on ")
            .with(Tone::Id, &thread_short),
        (AwaitAction::Clear, false) => Line::toned(
            Tone::Dim,
            format!("Thread {thread_short} has no awaiting handles"),
        ),
        (AwaitAction::Set(handles), _) => Line::toned(Tone::Done, "✓")
            .with(Tone::Plain, " Set awaiting on ")
            .with(Tone::Id, &thread_short)
            .with(Tone::Who, format!(": {}", handles.join(", "))),
        (AwaitAction::Escalate(kind), true) => Line::toned(Tone::Done, "✓")
            .with(Tone::Plain, " Escalated ")
            .with(Tone::Id, &thread_short)
            .with(Tone::Warning, format!(" to {kind}")),
        (AwaitAction::Escalate(kind), false) => Line::toned(
            Tone::Dim,
            format!("Thread {thread_short} is already {kind}"),
        ),
    };
    let fields = match action {
        AwaitAction::Set(handles) => fields.with("cleared", false).with("awaiting", handles),
        AwaitAction::Clear => fields
            .with("cleared", true)
            .with("awaiting", Vec::<String>::new()),
        AwaitAction::Escalate(kind) => fields.with("kind", kind),
    }
    .with(
        "publication",
        publication_name(executed.outcome.publication),
    );
    Ok(BoardCommandOutput::with_warnings(
        Reply::new(fields.into_value(), vec![line]),
        warnings,
    ))
}
