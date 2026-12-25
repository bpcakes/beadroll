use std::collections::BTreeSet;

use crate::board::{
    AwaitOpKind, AwaitOpRecord, BoardCaller, BoardCursor, BoardMessage, BoardProjection,
    BoardThread, ClearAwaiting, ValidatedCoverage, is_unseen_event, recompute_awaiting,
};
use crate::id::EventId;

pub(in super::super) fn cursor_delivered_or_owned(
    thread_uid: EventId,
    msg: &BoardMessage,
    cursor: &BoardCursor,
    coverage: &ValidatedCoverage<'_>,
    caller: &BoardCaller,
) -> bool {
    if caller.owns(&msg.actor) {
        return true;
    }
    if is_unseen_event(cursor, coverage, thread_uid, msg.uid) {
        return false;
    }
    if msg.is_retracted()
        && cursor
            .threads
            .get(&thread_uid)
            .is_some_and(|tc| tc.retracted_overflow_digest.is_some())
    {
        return false;
    }
    coverage.covers_by_thread_only(thread_uid, msg.uid)
}

pub(super) fn thread_has_retracted_personal_history(
    projection: &BoardProjection,
    thread: &BoardThread,
    cursor: &BoardCursor,
    coverage: &ValidatedCoverage<'_>,
    caller: &BoardCaller,
) -> bool {
    let delivered_or_owned =
        |msg: &BoardMessage| cursor_delivered_or_owned(thread.uid, msg, cursor, coverage, caller);
    let has_retracted_delivered = thread.message_order.iter().any(|&uid| {
        projection
            .message(uid)
            .is_some_and(|msg| msg.is_retracted() && delivered_or_owned(msg))
    });
    if !has_retracted_delivered {
        return false;
    }
    let handle = caller.handle();
    let root_retracted = projection.root_retracted(thread.uid);
    let message_involves_caller = thread.message_order.iter().any(|&uid| {
        let Some(msg) = projection.message(uid) else {
            return false;
        };
        if (root_retracted || msg.is_retracted()) && !delivered_or_owned(msg) {
            return false;
        }
        if caller.owns(&msg.actor)
            || msg
                .mentions
                .iter()
                .any(|mention| mention == handle || mention == "all")
        {
            return true;
        }
        msg.reply_to.is_some_and(|parent_uid| {
            projection
                .message(parent_uid)
                .is_some_and(|parent| caller.owns(&parent.actor))
        })
    });
    if message_involves_caller {
        return true;
    }
    if thread
        .await_ops
        .iter()
        .any(|op| matches!(op.kind, AwaitOpKind::ThreadAwait { .. }) && caller.owns(&op.actor))
    {
        return true;
    }
    if thread.awaiting.actionable_for(handle).is_actionable() {
        return true;
    }
    delivered_historical_await(projection, thread, cursor, coverage, caller)
}

fn delivered_historical_await(
    projection: &BoardProjection,
    thread: &BoardThread,
    cursor: &BoardCursor,
    coverage: &ValidatedCoverage<'_>,
    caller: &BoardCaller,
) -> bool {
    let handle = caller.handle();
    let mismatched = projection.mismatched_answers(thread);
    let op_delivered = |op: &AwaitOpRecord| match &op.kind {
        AwaitOpKind::ThreadOpen { .. } | AwaitOpKind::MessageAdd { .. } => {
            projection.message(op.event_id).is_some_and(|msg| {
                cursor_delivered_or_owned(thread.uid, msg, cursor, coverage, caller)
            })
        }
        AwaitOpKind::ThreadAwait { .. } => {
            caller.owns(&op.actor)
                || (!is_unseen_event(cursor, coverage, thread.uid, op.event_id)
                    && coverage.covers_by_thread_only(thread.uid, op.event_id))
        }
        AwaitOpKind::ThreadClose => false,
    };
    let historical_ops: Vec<AwaitOpRecord> = thread
        .await_ops
        .iter()
        .filter(|op| !mismatched.contains(&op.event_id) && op_delivered(op))
        .filter_map(|op| {
            let kind = match &op.kind {
                AwaitOpKind::ThreadOpen { awaiting } => AwaitOpKind::ThreadOpen {
                    awaiting: awaiting.clone(),
                },
                AwaitOpKind::MessageAdd {
                    await_answer,
                    await_add,
                    ..
                } => AwaitOpKind::MessageAdd {
                    await_answer: (op.actor.name != handle).then_some(*await_answer).flatten(),
                    await_add: await_add.clone(),
                    await_clear: ClearAwaiting::Keep,
                },
                AwaitOpKind::ThreadAwait { await_add, .. } => AwaitOpKind::ThreadAwait {
                    await_replace: None,
                    await_add: await_add.clone(),
                    await_clear: ClearAwaiting::Keep,
                    kind: None,
                },
                AwaitOpKind::ThreadClose => return None,
            };
            Some(AwaitOpRecord {
                event_id: op.event_id,
                actor: op.actor.clone(),
                at_ms: op.at_ms,
                kind,
            })
        })
        .collect();
    recompute_awaiting(&historical_ops, &BTreeSet::new(), projection.ancestry())
        .actionable_for(handle)
        .is_actionable()
}
