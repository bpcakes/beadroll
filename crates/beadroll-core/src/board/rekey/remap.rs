use super::super::event::{BoardOp, MessageAwaitDelta};
use super::RekeyContext;
use crate::id::EventId;

pub(super) fn remap_op(
    op: &BoardOp,
    direct_surviving: &[EventId],
    ctx: &RekeyContext<'_>,
) -> Result<BoardOp, String> {
    match op {
        BoardOp::ThreadOpen {
            channel,
            body,
            kind,
            awaiting,
        } => Ok(BoardOp::ThreadOpen {
            channel: channel.clone(),
            body: body.clone(),
            kind: kind.clone(),
            awaiting: awaiting.clone(),
        }),
        BoardOp::MessageAdd {
            thread_uid,
            body,
            reply_to,
            await_delta,
        } => remap_message_add(
            *thread_uid,
            body,
            *reply_to,
            await_delta,
            direct_surviving,
            ctx,
        ),
        BoardOp::ThreadStatus {
            thread_uid,
            status,
            reason,
        } => {
            let new_thread = resolve_thread(*thread_uid, direct_surviving, ctx)?;
            Ok(BoardOp::ThreadStatus {
                thread_uid: new_thread,
                status: *status,
                reason: reason.clone(),
            })
        }
        BoardOp::ThreadAwait { thread_uid, delta } => {
            let new_thread = resolve_thread(*thread_uid, direct_surviving, ctx)?;
            Ok(BoardOp::ThreadAwait {
                thread_uid: new_thread,
                delta: delta.clone(),
            })
        }
        BoardOp::MessageRetract {
            message_uid,
            state,
            reason,
        } => {
            let new_msg = resolve_message(*message_uid, direct_surviving, ctx)?;
            Ok(BoardOp::MessageRetract {
                message_uid: new_msg,
                state: *state,
                reason: reason.clone(),
            })
        }
        BoardOp::Checkpoint => Err("checkpoint is handled as pass-through".to_owned()),
    }
}

fn remap_message_add(
    thread_uid: EventId,
    body: &str,
    reply_to: Option<EventId>,
    await_delta: &MessageAwaitDelta,
    direct_surviving: &[EventId],
    ctx: &RekeyContext<'_>,
) -> Result<BoardOp, String> {
    let new_thread = resolve_thread(thread_uid, direct_surviving, ctx)?;
    let new_reply = match reply_to {
        None => None,
        Some(rt) => Some(resolve_reply_in_thread(
            rt,
            new_thread,
            direct_surviving,
            ctx,
        )?),
    };
    Ok(BoardOp::MessageAdd {
        thread_uid: new_thread,
        body: body.to_owned(),
        reply_to: new_reply,
        await_delta: await_delta.clone(),
    })
}

fn surviving_target_reachable(
    uid: EventId,
    direct_surviving: &[EventId],
    ctx: &RekeyContext<'_>,
) -> bool {
    let ancestry = ctx.surviving.ancestry();
    let Some(node) = ancestry.get(uid) else {
        return false;
    };
    ctx.last_new_base_cover.reaches_node(ancestry, node)
        || direct_surviving
            .iter()
            .any(|&dep| ancestry.reaches_or_eq(dep, uid))
}

fn resolve_thread(
    uid: EventId,
    direct_surviving: &[EventId],
    ctx: &RekeyContext<'_>,
) -> Result<EventId, String> {
    if let Some(&remapped) = ctx.remapped_threads.get(&uid) {
        return Ok(remapped);
    }
    if ctx.surviving.thread(uid).is_some() && surviving_target_reachable(uid, direct_surviving, ctx)
    {
        return Ok(uid);
    }
    Err(format!(
        "thread target {uid} vanished or is not reachable from surviving causal past"
    ))
}

fn resolve_message(
    uid: EventId,
    direct_surviving: &[EventId],
    ctx: &RekeyContext<'_>,
) -> Result<EventId, String> {
    if let Some(&(remapped, _)) = ctx.remapped_messages.get(&uid) {
        return Ok(remapped);
    }
    if ctx.surviving.message(uid).is_some()
        && surviving_target_reachable(uid, direct_surviving, ctx)
    {
        return Ok(uid);
    }
    Err(format!(
        "message target {uid} vanished or is not reachable from surviving causal past"
    ))
}

fn resolve_reply_in_thread(
    reply_uid: EventId,
    target_thread: EventId,
    direct_surviving: &[EventId],
    ctx: &RekeyContext<'_>,
) -> Result<EventId, String> {
    if let Some(&(remapped, msg_thread)) = ctx.remapped_messages.get(&reply_uid) {
        return if msg_thread == target_thread {
            Ok(remapped)
        } else {
            Err(format!(
                "reply_to target {reply_uid} does not belong to thread {target_thread}"
            ))
        };
    }
    if ctx
        .surviving
        .message(reply_uid)
        .is_some_and(|msg| msg.thread_uid == target_thread)
        && surviving_target_reachable(reply_uid, direct_surviving, ctx)
    {
        return Ok(reply_uid);
    }
    Err(format!(
        "reply_to target {reply_uid} vanished or is not reachable from surviving causal past"
    ))
}
