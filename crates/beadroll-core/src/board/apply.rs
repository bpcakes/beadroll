use std::collections::BTreeMap;

use super::ancestry::BoardAncestry;
use super::awaiting::{AwaitOpKind, AwaitOpRecord, ThreadAwaiting};
use super::event::{
    ActorMeta, BoardOp, MessageAwaitDelta, RetractState, ThreadAwaitDelta, ThreadStatus,
};
use super::grammar::extract_mentions;
use super::state::{BoardMessage, BoardThread, KindHead, RetractHead, StatusHead, apply_register};
use crate::id::EventId;
use crate::state::IdMap;

pub(crate) fn op_target(id: EventId, op: &BoardOp) -> Option<EventId> {
    match op {
        BoardOp::ThreadOpen { .. } => Some(id),
        BoardOp::MessageAdd { thread_uid, .. }
        | BoardOp::ThreadStatus { thread_uid, .. }
        | BoardOp::ThreadAwait { thread_uid, .. } => Some(*thread_uid),
        BoardOp::MessageRetract { message_uid, .. } => Some(*message_uid),
        BoardOp::Checkpoint => None,
    }
}

pub(crate) struct ApplyContext<'a> {
    pub(crate) ancestry: &'a BoardAncestry,
    pub(crate) threads: &'a mut BTreeMap<EventId, BoardThread>,
    pub(crate) msg_heads: &'a mut BTreeMap<EventId, Vec<EventId>>,
    pub(crate) messages: &'a mut BTreeMap<EventId, BoardMessage>,
}

pub(crate) fn apply_op(
    id: EventId,
    actor: &ActorMeta,
    op: &BoardOp,
    ctx: &mut ApplyContext<'_>,
) -> Result<(), String> {
    match op {
        BoardOp::ThreadOpen {
            channel,
            body,
            kind,
            awaiting,
        } => {
            apply_thread_open(id, actor, channel, body, kind, awaiting, ctx);
            Ok(())
        }
        BoardOp::MessageAdd {
            thread_uid,
            body,
            reply_to,
            await_delta,
        } => apply_message_add(id, actor, *thread_uid, body, *reply_to, await_delta, ctx),
        BoardOp::ThreadStatus {
            thread_uid,
            status,
            reason,
        } => apply_thread_status(id, actor, *thread_uid, *status, reason.as_deref(), ctx),
        BoardOp::ThreadAwait { thread_uid, delta } => {
            apply_thread_await(id, actor, *thread_uid, delta, ctx)
        }
        BoardOp::MessageRetract {
            message_uid,
            state,
            reason,
        } => apply_message_retract(id, actor, *message_uid, *state, reason.as_deref(), ctx),
        BoardOp::Checkpoint => Ok(()),
    }
}

fn apply_thread_open(
    id: EventId,
    actor: &ActorMeta,
    channel: &str,
    body: &str,
    kind: &str,
    awaiting: &[String],
    ctx: &mut ApplyContext<'_>,
) {
    let at_ms = id.millis();
    let mut await_ops = Vec::new();
    if !awaiting.is_empty() {
        await_ops.push(AwaitOpRecord {
            event_id: id,
            actor: actor.name.clone(),
            at_ms,
            kind: AwaitOpKind::ThreadOpen {
                awaiting: awaiting.to_vec(),
            },
        });
    }
    let thread = BoardThread {
        uid: id,
        channel: channel.to_owned(),
        message_order: vec![id],
        had_branch: false,
        status_heads: IdMap::of(
            id,
            StatusHead {
                status: ThreadStatus::Open,
                reason: None,
                by: actor.name.clone(),
                at_ms,
            },
        ),
        kind_heads: IdMap::of(
            id,
            KindHead {
                kind: kind.to_owned(),
                by: actor.name.clone(),
                at_ms,
            },
        ),
        awaiting: ThreadAwaiting::default(),
        await_ops,
    };
    let root = BoardMessage {
        uid: id,
        thread_uid: id,
        reply_to: None,
        actor: actor.clone(),
        at_ms,
        body: body.to_owned(),
        mentions: extract_mentions(body),
        retract_heads: IdMap::default(),
    };
    ctx.threads.insert(id, thread);
    ctx.msg_heads.insert(id, vec![id]);
    ctx.messages.insert(id, root);
}

fn apply_message_add(
    id: EventId,
    actor: &ActorMeta,
    thread_uid: EventId,
    body: &str,
    reply_to: Option<EventId>,
    await_delta: &MessageAwaitDelta,
    ctx: &mut ApplyContext<'_>,
) -> Result<(), String> {
    if !ctx.threads.contains_key(&thread_uid) || !ctx.ancestry.reaches(id, thread_uid) {
        return Err(format!(
            "message_add target {thread_uid} is not a causally visible thread"
        ));
    }
    if let Some(reply) = reply_to {
        let valid_reply = ctx
            .messages
            .get(&reply)
            .is_some_and(|msg| msg.thread_uid == thread_uid)
            && ctx.ancestry.reaches(id, reply);
        if !valid_reply {
            return Err(format!(
                "message_add reply_to {reply} is not a causally visible message in thread {thread_uid}"
            ));
        }
    }
    let Some(thread) = ctx.threads.get_mut(&thread_uid) else {
        return Err(format!("thread {thread_uid} missing"));
    };
    let heads = ctx.msg_heads.entry(thread_uid).or_default();
    if heads.iter().all(|&h| ctx.ancestry.reaches(id, h)) {
        heads.clear();
        heads.push(id);
    } else {
        thread.had_branch = true;
        heads.retain(|&h| !ctx.ancestry.reaches(id, h));
        heads.push(id);
    }
    thread.message_order.push(id);
    let at_ms = id.millis();
    if !await_delta.is_empty() {
        thread.await_ops.push(AwaitOpRecord {
            event_id: id,
            actor: actor.name.clone(),
            at_ms,
            kind: AwaitOpKind::MessageAdd {
                await_answer: await_delta.await_answer,
                await_add: await_delta.await_add.clone(),
                await_clear: await_delta.await_clear,
            },
        });
    }
    ctx.messages.insert(
        id,
        BoardMessage {
            uid: id,
            thread_uid,
            reply_to,
            actor: actor.clone(),
            at_ms,
            body: body.to_owned(),
            mentions: extract_mentions(body),
            retract_heads: IdMap::default(),
        },
    );
    Ok(())
}

fn apply_thread_status(
    id: EventId,
    actor: &ActorMeta,
    thread_uid: EventId,
    status: ThreadStatus,
    reason: Option<&str>,
    ctx: &mut ApplyContext<'_>,
) -> Result<(), String> {
    if !ctx.ancestry.reaches(id, thread_uid) {
        return Err(format!(
            "thread_status target {thread_uid} is not causally visible"
        ));
    }
    let Some(thread) = ctx.threads.get_mut(&thread_uid) else {
        return Err(format!("thread_status target {thread_uid} is not a thread"));
    };
    let at_ms = id.millis();
    apply_register(
        &mut thread.status_heads,
        id,
        StatusHead {
            status,
            reason: reason.map(str::to_owned),
            by: actor.name.clone(),
            at_ms,
        },
        ctx.ancestry,
    );
    if status.clears_awaiting() {
        thread.await_ops.push(AwaitOpRecord {
            event_id: id,
            actor: actor.name.clone(),
            at_ms,
            kind: AwaitOpKind::ThreadClose,
        });
    }
    Ok(())
}

fn apply_thread_await(
    id: EventId,
    actor: &ActorMeta,
    thread_uid: EventId,
    delta: &ThreadAwaitDelta,
    ctx: &mut ApplyContext<'_>,
) -> Result<(), String> {
    if !ctx.ancestry.reaches(id, thread_uid) {
        return Err(format!(
            "thread_await target {thread_uid} is not causally visible"
        ));
    }
    let Some(thread) = ctx.threads.get_mut(&thread_uid) else {
        return Err(format!("thread_await target {thread_uid} is not a thread"));
    };
    let at_ms = id.millis();
    if let Some(kind) = &delta.kind {
        apply_register(
            &mut thread.kind_heads,
            id,
            KindHead {
                kind: kind.clone(),
                by: actor.name.clone(),
                at_ms,
            },
            ctx.ancestry,
        );
    }
    if delta.has_await_mutation() {
        thread.await_ops.push(AwaitOpRecord {
            event_id: id,
            actor: actor.name.clone(),
            at_ms,
            kind: AwaitOpKind::ThreadAwait {
                await_replace: delta.await_replace.clone(),
                await_add: delta.await_add.clone(),
                await_clear: delta.await_clear,
            },
        });
    }
    Ok(())
}

fn apply_message_retract(
    id: EventId,
    actor: &ActorMeta,
    message_uid: EventId,
    state: RetractState,
    reason: Option<&str>,
    ctx: &mut ApplyContext<'_>,
) -> Result<(), String> {
    if !ctx.ancestry.reaches(id, message_uid) {
        return Err(format!(
            "message_retract target {message_uid} is not causally visible"
        ));
    }
    let Some(msg) = ctx.messages.get_mut(&message_uid) else {
        return Err(format!(
            "message_retract target {message_uid} is not a message"
        ));
    };
    apply_register(
        &mut msg.retract_heads,
        id,
        RetractHead {
            state,
            reason: reason.map(str::to_owned),
            by: actor.name.clone(),
            at_ms: id.millis(),
        },
        ctx.ancestry,
    );
    Ok(())
}
