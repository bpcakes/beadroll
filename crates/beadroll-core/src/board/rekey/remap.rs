use std::collections::BTreeSet;

use super::super::event::{BoardOp, MessageAwaitDelta};
use super::RekeyContext;
use crate::id::EventId;

pub(super) struct RemappedOp {
    pub(super) op: BoardOp,
    pub(super) surviving_targets: Vec<EventId>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TargetOrigin {
    Remapped,
    Surviving,
}

fn require_in_past(
    kind: &str,
    uid: EventId,
    original_past: &BTreeSet<EventId>,
) -> Result<(), String> {
    if !original_past.contains(&uid) {
        return Err(format!(
            "{kind} target {uid} was not in original causal past"
        ));
    }
    Ok(())
}

fn surviving_vec(uid: EventId, origin: TargetOrigin) -> Vec<EventId> {
    if origin == TargetOrigin::Surviving {
        vec![uid]
    } else {
        Vec::new()
    }
}

pub(super) fn remap_op(
    op: &BoardOp,
    original_past: &BTreeSet<EventId>,
    ctx: &mut RekeyContext<'_>,
) -> Result<RemappedOp, String> {
    match op {
        BoardOp::ThreadOpen {
            channel,
            body,
            kind,
            awaiting,
        } => Ok(RemappedOp {
            op: BoardOp::ThreadOpen {
                channel: channel.clone(),
                body: body.clone(),
                kind: kind.clone(),
                awaiting: awaiting.clone(),
            },
            surviving_targets: Vec::new(),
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
            original_past,
            ctx,
        ),
        BoardOp::ThreadStatus {
            thread_uid,
            status,
            reason,
        } => {
            require_in_past("thread", *thread_uid, original_past)?;
            let (new_thread, origin) = resolve_thread(*thread_uid, ctx)
                .ok_or_else(|| format!("thread target {thread_uid} vanished"))?;
            Ok(RemappedOp {
                op: BoardOp::ThreadStatus {
                    thread_uid: new_thread,
                    status: *status,
                    reason: reason.clone(),
                },
                surviving_targets: surviving_vec(new_thread, origin),
            })
        }
        BoardOp::ThreadAwait { thread_uid, delta } => {
            require_in_past("thread", *thread_uid, original_past)?;
            let (new_thread, origin) = resolve_thread(*thread_uid, ctx)
                .ok_or_else(|| format!("thread target {thread_uid} vanished"))?;
            Ok(RemappedOp {
                op: BoardOp::ThreadAwait {
                    thread_uid: new_thread,
                    delta: delta.clone(),
                },
                surviving_targets: surviving_vec(new_thread, origin),
            })
        }
        BoardOp::MessageRetract {
            message_uid,
            state,
            reason,
        } => {
            require_in_past("message", *message_uid, original_past)?;
            let (new_msg, origin) = resolve_message(*message_uid, ctx)
                .ok_or_else(|| format!("message target {message_uid} vanished"))?;
            Ok(RemappedOp {
                op: BoardOp::MessageRetract {
                    message_uid: new_msg,
                    state: *state,
                    reason: reason.clone(),
                },
                surviving_targets: surviving_vec(new_msg, origin),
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
    original_past: &BTreeSet<EventId>,
    ctx: &mut RekeyContext<'_>,
) -> Result<RemappedOp, String> {
    require_in_past("thread", thread_uid, original_past)?;
    let (new_thread, thread_origin) = resolve_thread(thread_uid, ctx)
        .ok_or_else(|| format!("thread target {thread_uid} vanished"))?;
    let mut surviving_targets = surviving_vec(new_thread, thread_origin);
    let new_reply = match reply_to {
        None => None,
        Some(rt) => {
            require_in_past("reply_to", rt, original_past)?;
            let (resolved, reply_origin) = resolve_reply_in_thread(rt, new_thread, ctx)
                .ok_or_else(|| format!("reply_to target {rt} vanished"))?;
            if reply_origin == TargetOrigin::Surviving {
                surviving_targets.push(resolved);
            }
            Some(resolved)
        }
    };
    Ok(RemappedOp {
        op: BoardOp::MessageAdd {
            thread_uid: new_thread,
            body: body.to_owned(),
            reply_to: new_reply,
            await_delta: await_delta.clone(),
        },
        surviving_targets,
    })
}

fn resolve_thread(uid: EventId, ctx: &mut RekeyContext<'_>) -> Option<(EventId, TargetOrigin)> {
    if let Some(&remapped) = ctx.remapped_threads.get(&uid) {
        return Some((remapped, TargetOrigin::Remapped));
    }
    if ctx.surviving.thread(uid).is_some() && ctx.history.is_verified_surviving(uid, ctx.surviving)
    {
        return Some((uid, TargetOrigin::Surviving));
    }
    None
}

fn resolve_message(uid: EventId, ctx: &mut RekeyContext<'_>) -> Option<(EventId, TargetOrigin)> {
    if let Some(&(remapped, _)) = ctx.remapped_messages.get(&uid) {
        return Some((remapped, TargetOrigin::Remapped));
    }
    if ctx.surviving.message(uid).is_some() && ctx.history.is_verified_surviving(uid, ctx.surviving)
    {
        return Some((uid, TargetOrigin::Surviving));
    }
    None
}

fn resolve_reply_in_thread(
    reply_uid: EventId,
    target_thread: EventId,
    ctx: &mut RekeyContext<'_>,
) -> Option<(EventId, TargetOrigin)> {
    if let Some(&(remapped, msg_thread)) = ctx.remapped_messages.get(&reply_uid) {
        return (msg_thread == target_thread).then_some((remapped, TargetOrigin::Remapped));
    }
    if ctx
        .surviving
        .message(reply_uid)
        .is_some_and(|msg| msg.thread_uid == target_thread)
        && ctx.history.is_verified_surviving(reply_uid, ctx.surviving)
    {
        return Some((reply_uid, TargetOrigin::Surviving));
    }
    None
}
