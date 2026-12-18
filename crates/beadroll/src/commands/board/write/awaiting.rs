use beadroll_core::board::{BoardOp, ClearAwaiting, ThreadAwaitDelta};
use beadroll_core::json::Fields;
use beadroll_store::BoardIdentityMode;
use beadroll_sync::plan_ask_await_delta;

use super::super::{
    AskAction, AskArgs, BoardCommandOutput, BoardContext, EscalateArgs, derive_identity,
    publication_name, select_board,
};
use super::{
    ensure_unretracted_root, resolve_thread_in_tx, run_board_emit, validate_ask_handles,
    write_warnings,
};
use crate::commands::{Failure, Line, Reply, Tone};

pub(crate) fn ask(ctx: &BoardContext, args: AskArgs) -> Result<BoardCommandOutput, Failure> {
    let action = match args.action {
        AskAction::Clear => AskAction::Clear,
        AskAction::Set(handles) => AskAction::Set(validate_ask_handles(&handles, "HANDLE")?),
    };
    let selected = select_board(ctx, args.board.as_deref())?;
    let replica = selected.store.read_verified_binding()?.replica;
    let identity = derive_identity(
        ctx,
        &selected,
        replica,
        args.as_handle.as_deref(),
        BoardIdentityMode::Write,
    )?;

    let thread_raw = args.thread_id;
    let actor_name = identity.actor.name.clone();
    let is_clear = matches!(action, AskAction::Clear);
    let requested = match &action {
        AskAction::Set(handles) => handles.clone(),
        AskAction::Clear => Vec::new(),
    };

    let outcome = run_board_emit(
        &selected.store,
        &identity.actor,
        args.write_mode,
        move |proj, binding| {
            let prefix = binding.prefix.as_str();
            let thread_uid = resolve_thread_in_tx(proj, prefix, &thread_raw)?;
            ensure_unretracted_root(proj, prefix, thread_uid)?;
            let thread_short = proj
                .thread_short_id(prefix, thread_uid)
                .unwrap_or_else(|| thread_uid.to_string());
            let delta = match &action {
                AskAction::Clear => ThreadAwaitDelta {
                    await_replace: None,
                    await_add: Vec::new(),
                    await_clear: ClearAwaiting::Clear,
                    kind: None,
                },
                AskAction::Set(handles) => {
                    plan_ask_await_delta(proj, thread_uid, &actor_name, handles)
                        .map_err(Failure::from)?
                }
            };
            Ok((
                BoardOp::ThreadAwait { thread_uid, delta },
                (thread_uid, thread_short),
            ))
        },
    )?;

    let (thread_uid, thread_short) = outcome.value;
    let warnings = write_warnings(&selected.alias, outcome.publication, outcome.warnings);
    let fields = Fields::new()
        .with("board", selected.alias.as_str())
        .with("thread_id", thread_short.as_str())
        .with("thread_uid", thread_uid.to_string())
        .with("event_id", outcome.event_id.to_string())
        .with("cleared", is_clear)
        .with("awaiting", requested.clone())
        .with("publication", publication_name(outcome.publication))
        .into_value();
    let line = if is_clear {
        Line::toned(Tone::Done, "✓")
            .with(Tone::Plain, " Cleared awaiting on ")
            .with(Tone::Id, &thread_short)
    } else {
        Line::toned(Tone::Done, "✓")
            .with(Tone::Plain, " Set awaiting on ")
            .with(Tone::Id, &thread_short)
            .with(Tone::Who, format!(": {}", requested.join(", ")))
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
    let selected = select_board(ctx, args.board.as_deref())?;
    let replica = selected.store.read_verified_binding()?.replica;
    let identity = derive_identity(
        ctx,
        &selected,
        replica,
        args.as_handle.as_deref(),
        BoardIdentityMode::Write,
    )?;

    let thread_raw = args.thread_id;
    let kind = args.kind;
    let op_kind = kind.clone();
    let outcome = run_board_emit(
        &selected.store,
        &identity.actor,
        args.write_mode,
        move |proj, binding| {
            let prefix = binding.prefix.as_str();
            let thread_uid = resolve_thread_in_tx(proj, prefix, &thread_raw)?;
            ensure_unretracted_root(proj, prefix, thread_uid)?;
            let thread_short = proj
                .thread_short_id(prefix, thread_uid)
                .unwrap_or_else(|| thread_uid.to_string());
            let delta = ThreadAwaitDelta {
                await_replace: None,
                await_add: Vec::new(),
                await_clear: ClearAwaiting::Keep,
                kind: Some(op_kind),
            };
            Ok((
                BoardOp::ThreadAwait { thread_uid, delta },
                (thread_uid, thread_short),
            ))
        },
    )?;

    let (thread_uid, thread_short) = outcome.value;
    let warnings = write_warnings(&selected.alias, outcome.publication, outcome.warnings);
    let fields = Fields::new()
        .with("board", selected.alias.as_str())
        .with("thread_id", thread_short.as_str())
        .with("thread_uid", thread_uid.to_string())
        .with("event_id", outcome.event_id.to_string())
        .with("kind", kind.as_str())
        .with("publication", publication_name(outcome.publication))
        .into_value();
    let line = Line::toned(Tone::Done, "✓")
        .with(Tone::Plain, " Escalated ")
        .with(Tone::Id, &thread_short)
        .with(Tone::Warning, format!(" to {kind}"));
    Ok(BoardCommandOutput::with_warnings(
        Reply::new(fields, vec![line]),
        warnings,
    ))
}
