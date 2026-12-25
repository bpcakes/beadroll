use std::ffi::OsStr;

use beadroll_core::board::{BoardOp, BoardProjection, count_thread_unseen, thread_is_mine};
use beadroll_core::code::Code;
use beadroll_core::id::EventId;
use beadroll_core::json::{Fields, Value};
use beadroll_store::{BoardBinding, BoardIdentity, load_board_cursor_readonly};
use beadroll_sync::{BoardTxPlan, BoardWriteMode, plan_reply_await_delta};

use super::super::details::MessageView;
use super::super::{
    BoardCommandOutput, BoardContext, ReplyArgs, SelectedBoard, UnreadGuard, display_message_id,
    display_thread_id, publication_name,
};
use super::{
    ExecutedBoardWrite, emitted_message, ensure_unretracted_root, execute_board_write,
    message_reply, resolve_message_in_tx, resolve_thread_in_tx, validate_ask_handles,
};
use crate::commands::{Failure, counted};

pub(super) struct PlannedReply {
    pub(super) thread_uid: EventId,
    pub(super) thread_short_id: String,
    pub(super) reply_to: Option<(EventId, String)>,
    pub(super) answered: Option<&'static [&'static str]>,
    pub(super) added: Vec<String>,
    pub(super) cleared: bool,
}

pub(super) struct ReplyPlanInput<'a> {
    pub(super) thread_raw: &'a str,
    pub(super) reply_to_raw: Option<&'a str>,
    pub(super) body: &'a str,
    pub(super) actor_name: &'a str,
    pub(super) await_mode: beadroll_sync::ReplyAwaitMode,
    pub(super) extra_ask: &'a [String],
}

pub(super) fn plan_reply_in_tx(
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

/// Checked on the projection the reply appends to, so concurrent arrivals are caught too.
pub(super) fn refuse_unread(
    ctx: &BoardContext,
    selected: &SelectedBoard,
    proj: &BoardProjection,
    binding: &BoardBinding,
    identity: &BoardIdentity,
    as_handle: Option<&OsStr>,
    thread_raw: &str,
) -> Result<(), Failure> {
    let prefix = binding.prefix.as_str();
    let thread_uid = resolve_thread_in_tx(proj, prefix, thread_raw)?;
    ensure_unretracted_root(proj, prefix, thread_uid)?;
    let now = ctx.detached.clock.real_ms();
    let cursor = load_board_cursor_readonly(&selected.store, proj, &identity.caller, now)?;
    let unseen = count_thread_unseen(proj, &cursor, &identity.caller, thread_uid);
    if unseen.is_empty() {
        return Ok(());
    }
    let id = display_thread_id(proj, prefix, thread_uid);
    let summary = if unseen.awaits == 0 {
        counted(unseen.messages, "unread message", "unread messages")
    } else {
        counted(unseen.total(), "unread item", "unread items")
    };
    let mine = if proj
        .thread(thread_uid)
        .is_some_and(|thread| thread_is_mine(proj, thread, &identity.caller))
    {
        " --mine"
    } else {
        ""
    };
    let explicit = if as_handle.is_some()
        || ctx.actor_flag.is_some()
        || ctx.original.var("BEAD_ACTOR").is_some()
    {
        format!(" --as {}", identity.actor.name)
    } else {
        String::new()
    };
    Err(Failure::new(
        Code::ExpectationMismatch,
        format!("thread {id} has {summary} you have not read; nothing was sent"),
    )
    .with_hint(format!(
        "Run `bead board inbox --board {}{mine}{explicit}`, then decide whether the reply still stands.",
        selected.alias
    )))
}

pub(crate) fn reply(ctx: &BoardContext, args: ReplyArgs) -> Result<BoardCommandOutput, Failure> {
    let write_mode = match (args.unread, args.write_mode) {
        (UnreadGuard::Refuse, BoardWriteMode::Offline) => {
            return Err(Failure::new(
                Code::Usage,
                "--expect-read cannot be used with --offline",
            ));
        }
        (UnreadGuard::Refuse, BoardWriteMode::Online) => BoardWriteMode::RequirePull,
        (_, mode) => mode,
    };
    let extra_ask = validate_ask_handles(&args.ask, "--ask")?;
    let executed = execute_board_write(
        ctx,
        args.board.as_deref(),
        args.as_handle.as_deref(),
        write_mode,
        |proj, binding, identity, selected| {
            if args.unread == UnreadGuard::Refuse {
                super::guard::ensure_selected(selected, None)?;
                refuse_unread(
                    ctx,
                    selected,
                    proj,
                    binding,
                    identity,
                    args.as_handle.as_deref(),
                    &args.thread_id,
                )?;
            }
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

pub(super) fn finish_reply(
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
