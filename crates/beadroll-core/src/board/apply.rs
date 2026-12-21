use std::collections::BTreeMap;

use super::ancestry::BoardAncestry;
use super::awaiting::{AwaitOpKind, AwaitOpRecord, ThreadAwaiting};
use super::event::{
    ActorMeta, BoardOp, MessageAwaitDelta, RetractState, ThreadAwaitDelta, ThreadStatus,
};
use super::grammar::extract_mentions;
use super::state::{
    BoardMessage, BoardThread, KindHead, MessageRetraction, RegisterCandidates, RetractHead,
    StatusHead, record_register_candidate,
};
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
    pub(crate) linear_tip: &'a mut BTreeMap<EventId, EventId>,
    pub(crate) messages: &'a mut BTreeMap<EventId, BoardMessage>,
    pub(crate) status_candidates: &'a mut BTreeMap<EventId, RegisterCandidates<StatusHead>>,
    pub(crate) kind_candidates: &'a mut BTreeMap<EventId, RegisterCandidates<KindHead>>,
    pub(crate) retract_candidates: &'a mut BTreeMap<EventId, RegisterCandidates<RetractHead>>,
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
            actor: actor.clone(),
            at_ms,
            kind: AwaitOpKind::ThreadOpen {
                awaiting: awaiting.to_vec(),
            },
        });
    }
    let thread = BoardThread {
        uid: id,
        channel: channel.to_owned(),
        opening_kind: kind.to_owned(),
        message_order: vec![id],
        retractions: Vec::new(),
        had_branch: false,
        status_heads: IdMap::default(),
        kind_heads: IdMap::default(),
        awaiting: ThreadAwaiting::default(),
        await_ops,
    };
    record_register_candidate(
        ctx.status_candidates.entry(id).or_default(),
        id,
        StatusHead {
            status: ThreadStatus::Open,
            reason: None,
            by: actor.name.clone(),
            at_ms,
        },
        ctx.ancestry,
    );
    record_register_candidate(
        ctx.kind_candidates.entry(id).or_default(),
        id,
        KindHead {
            kind: kind.to_owned(),
            by: actor.name.clone(),
            at_ms,
        },
        ctx.ancestry,
    );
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
    ctx.linear_tip.insert(id, id);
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
    if !thread.had_branch {
        let tip = ctx
            .linear_tip
            .get(&thread_uid)
            .copied()
            .unwrap_or(thread_uid);
        if ctx.ancestry.reaches(id, tip) {
            ctx.linear_tip.insert(thread_uid, id);
        } else {
            thread.had_branch = true;
        }
    }
    thread.message_order.push(id);
    let at_ms = id.millis();
    if !await_delta.is_empty() {
        thread.await_ops.push(AwaitOpRecord {
            event_id: id,
            actor: actor.clone(),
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
    record_register_candidate(
        ctx.status_candidates.entry(thread_uid).or_default(),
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
            actor: actor.clone(),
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
        record_register_candidate(
            ctx.kind_candidates.entry(thread_uid).or_default(),
            id,
            KindHead {
                kind: kind.clone(),
                by: actor.name.clone(),
                at_ms,
            },
            ctx.ancestry,
        );
    }
    thread.await_ops.push(AwaitOpRecord {
        event_id: id,
        actor: actor.clone(),
        at_ms,
        kind: AwaitOpKind::ThreadAwait {
            await_replace: delta.await_replace.clone(),
            await_add: delta.await_add.clone(),
            await_clear: delta.await_clear,
            kind: delta.kind.clone(),
        },
    });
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
    let Some(thread) = ctx
        .messages
        .get(&message_uid)
        .and_then(|msg| ctx.threads.get_mut(&msg.thread_uid))
    else {
        return Err(format!(
            "message_retract target {message_uid} is not a message"
        ));
    };
    thread.retractions.push(MessageRetraction {
        event_id: id,
        message_uid,
        state,
    });
    record_register_candidate(
        ctx.retract_candidates.entry(message_uid).or_default(),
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
