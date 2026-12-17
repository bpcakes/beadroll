use super::super::event::BoardOp;
use super::RekeyContext;
use crate::id::EventId;

pub(super) fn remap_op(
    op: &BoardOp,
    ctx: &RekeyContext<'_>,
) -> Result<(BoardOp, Vec<EventId>), String> {
    match op {
        BoardOp::ThreadOpen {
            channel,
            body,
            kind,
            awaiting,
        } => Ok((
            BoardOp::ThreadOpen {
                channel: channel.clone(),
                body: body.clone(),
                kind: kind.clone(),
                awaiting: awaiting.clone(),
            },
            Vec::new(),
        )),
        BoardOp::MessageAdd {
            thread_uid,
            body,
            reply_to,
            await_delta,
        } => {
            let new_thread = resolve_thread(*thread_uid, ctx)
                .ok_or_else(|| format!("thread target {thread_uid} vanished"))?;
            let mut required = vec![new_thread];
            let new_reply = match reply_to {
                None => None,
                Some(rt) => {
                    let resolved = resolve_reply_in_thread(*rt, new_thread, ctx)
                        .ok_or_else(|| format!("reply_to target {rt} vanished"))?;
                    required.push(resolved);
                    Some(resolved)
                }
            };
            Ok((
                BoardOp::MessageAdd {
                    thread_uid: new_thread,
                    body: body.clone(),
                    reply_to: new_reply,
                    await_delta: await_delta.clone(),
                },
                required,
            ))
        }
        BoardOp::ThreadStatus {
            thread_uid,
            status,
            reason,
        } => {
            let new_thread = resolve_thread(*thread_uid, ctx)
                .ok_or_else(|| format!("thread target {thread_uid} vanished"))?;
            Ok((
                BoardOp::ThreadStatus {
                    thread_uid: new_thread,
                    status: *status,
                    reason: reason.clone(),
                },
                vec![new_thread],
            ))
        }
        BoardOp::ThreadAwait { thread_uid, delta } => {
            let new_thread = resolve_thread(*thread_uid, ctx)
                .ok_or_else(|| format!("thread target {thread_uid} vanished"))?;
            Ok((
                BoardOp::ThreadAwait {
                    thread_uid: new_thread,
                    delta: delta.clone(),
                },
                vec![new_thread],
            ))
        }
        BoardOp::MessageRetract {
            message_uid,
            state,
            reason,
        } => {
            let new_msg = resolve_message(*message_uid, ctx)
                .ok_or_else(|| format!("message target {message_uid} vanished"))?;
            Ok((
                BoardOp::MessageRetract {
                    message_uid: new_msg,
                    state: *state,
                    reason: reason.clone(),
                },
                vec![new_msg],
            ))
        }
        BoardOp::Checkpoint => Err("checkpoint is handled as pass-through".to_owned()),
    }
}

fn resolve_thread(uid: EventId, ctx: &RekeyContext<'_>) -> Option<EventId> {
    if let Some(&remapped) = ctx.remapped_threads.get(&uid) {
        return Some(remapped);
    }
    ctx.surviving.thread(uid).map(|_| uid)
}

fn resolve_message(uid: EventId, ctx: &RekeyContext<'_>) -> Option<EventId> {
    if let Some(&(remapped, _)) = ctx.remapped_messages.get(&uid) {
        return Some(remapped);
    }
    ctx.surviving.message(uid).map(|_| uid)
}

fn resolve_reply_in_thread(
    reply_uid: EventId,
    target_thread: EventId,
    ctx: &RekeyContext<'_>,
) -> Option<EventId> {
    if let Some(&(remapped, msg_thread)) = ctx.remapped_messages.get(&reply_uid) {
        return (msg_thread == target_thread).then_some(remapped);
    }
    ctx.surviving
        .message(reply_uid)
        .filter(|msg| msg.thread_uid == target_thread)
        .map(|_| reply_uid)
}
