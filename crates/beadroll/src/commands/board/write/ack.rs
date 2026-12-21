use beadroll_core::board::{ActionableTag, AwaitOpKind, BoardOp, BoardProjection, BoardThread};
use beadroll_core::code::Code;
use beadroll_core::id::EventId;
use beadroll_core::json::Fields;
use beadroll_git::Deadline;
use beadroll_store::ProjectConfigSnapshot;
use beadroll_sync::{BoardTxPlan, BoardWriteMode, ReplyAwaitMode, plan_reply_await_delta};

use super::{
    BoardCommandOutput, BoardContext, ExecutedBoardWrite, display_thread_id, emitted_message,
    execute_board_write, guard, publication_name, resolve_thread_in_tx,
};
use crate::cli::IDENTITY_PROBE_TIMEOUT;
use crate::commands::board::{AckArgs, AckMode};
use crate::commands::{Failure, Line, Reply, Tone};

pub(crate) const RECEIPT: &str = "Acknowledged.";

fn decision_kind(kind: &str) -> bool {
    let kind = kind.trim();
    kind.eq_ignore_ascii_case("decision") || kind.eq_ignore_ascii_case("approval")
}

pub(crate) fn requires_decision(projection: &BoardProjection, thread: &BoardThread) -> bool {
    decision_kind(&thread.opening_kind)
        || thread.await_ops.iter().any(|op| {
            matches!(&op.kind, AwaitOpKind::ThreadAwait {kind: Some(kind), ..} if decision_kind(kind))
        })
        || projection.has_question_history(thread)
}

struct Receipt {
    thread_uid: EventId,
    thread_id: String,
    request: Option<ActionableTag>,
}

pub(crate) fn ack(ctx: &BoardContext, args: &AckArgs) -> Result<BoardCommandOutput, Failure> {
    let (expected, project) = match &args.mode {
        AckMode::Command(token) => (token.as_deref(), None),
        AckMode::Triage(token) => {
            let project = ProjectConfigSnapshot::capture(
                &ctx.original,
                Deadline::after(IDENTITY_PROBE_TIMEOUT).min(ctx.detached.git.deadline()),
                ctx.detached.git.cancellation(),
            )?;
            (Some(token.as_str()), Some(project))
        }
    };
    let executed = execute_board_write(
        ctx,
        args.board.as_deref(),
        args.as_handle.as_deref(),
        BoardWriteMode::RequirePull,
        |projection, binding, identity, selected| {
            let handle = identity.caller.handle();
            let read = |uid| {
                format!(
                    "bead board read --board {} --thread {uid} --as {handle}",
                    selected.alias
                )
            };
            let receipt = |thread_uid, request| Receipt {
                thread_uid,
                thread_id: display_thread_id(projection, &binding.prefix, thread_uid),
                request,
            };
            let Some(request) = guard::request(
                selected,
                projection,
                binding,
                identity,
                &args.thread_id,
                expected,
            )?
            else {
                if matches!(args.mode, AckMode::Triage(_)) {
                    return Err(guard::changed());
                }
                let uid = resolve_thread_in_tx(projection, &binding.prefix, &args.thread_id)?;
                if !projection.actionable_for(uid, handle).tags.is_empty() {
                    let thread = projection.thread(uid).ok_or_else(guard::changed)?;
                    return Err(Failure::new(
                        Code::Validation,
                        format!(
                            "this thread is {} with a pending request for {handle}",
                            thread.status().as_str()
                        ),
                    )
                    .with_hint(format!(
                        "Review the request with `{}`. To acknowledge it, reopen the thread first.",
                        read(uid)
                    )));
                }
                return Ok(BoardTxPlan::NoOp {
                    output: receipt(uid, None),
                });
            };
            let thread_uid = request.thread.uid;
            if requires_decision(projection, request.thread) {
                return Err(Failure::new(
                    Code::Validation,
                    "a receipt cannot answer a decision, approval or question with options",
                )
                .with_hint(format!(
                    "Review the thread with `{}`. Reply in your own words or use --choose KEY \
                     for a structured question.",
                    read(thread_uid)
                )));
            }
            let await_delta = plan_reply_await_delta(
                projection,
                thread_uid,
                handle,
                ReplyAwaitMode::Default,
                &[],
            )?;
            if project
                .as_ref()
                .is_some_and(|snapshot| !snapshot.unchanged())
            {
                return Err(guard::changed());
            }
            Ok(BoardTxPlan::Emit {
                op: BoardOp::MessageAdd {
                    thread_uid,
                    body: RECEIPT.to_owned(),
                    reply_to: request.tag.origin_msg,
                    await_delta,
                },
                output: receipt(thread_uid, Some(request.tag)),
            })
        },
    )?;
    report_receipt(&executed, &args.mode)
}

fn report_receipt(
    executed: &ExecutedBoardWrite<Receipt>,
    mode: &AckMode,
) -> Result<BoardCommandOutput, Failure> {
    let outcome = &executed.outcome;
    let receipt = &outcome.value;
    let handle = executed.identity.caller.handle();
    let mut fields = Fields::new()
        .with("board", executed.selected.alias.as_str())
        .with("author", handle)
        .with("thread_id", receipt.thread_id.as_str())
        .with("thread_uid", receipt.thread_uid)
        .with("changed", outcome.event_id.is_some())
        .with("publication", publication_name(outcome.publication));
    let line = if let Some(tag) = &receipt.request {
        let (message, id) = emitted_message(outcome)?;
        fields.extend(message.into_object());
        fields = fields
            .with("request_uid", tag.event_id)
            .with_some("reply_to_uid", tag.origin_msg)
            .with("await_answered", vec![tag.handoff.as_str()]);
        Line::toned(Tone::Done, "✓ Acknowledged ")
            .with(Tone::Id, &receipt.thread_id)
            .with(Tone::Plain, format!(" as {handle} ({})", id.text()))
    } else {
        Line::from(format!(
            "No open request for {handle} on {}.",
            receipt.thread_id
        ))
    };
    let mut lines = vec![line];
    if matches!(mode, AckMode::Triage(_)) {
        lines.push(Line::from(format!(
            "Publication {}",
            publication_name(outcome.publication)
        )));
    }
    Ok(BoardCommandOutput::with_notices(
        Reply::new(fields.into_value(), lines),
        executed.warnings(),
    ))
}
