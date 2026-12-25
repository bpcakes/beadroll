use crate::board::{
    AwaitOpKind, BoardCaller, BoardCursor, BoardMessage, BoardProjection, BoardThread,
    ValidatedCoverage, is_unseen_event,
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

/// Check whether a thread outside `thread_is_mine` has a delivered/owned retracted message
/// paired with direct personal involvement (authorship, `@mention`, direct reply to caller,
/// caller-authored `ThreadAwait`, or a currently active ask hidden only by a retracted root).
/// Already-cleared historical asks are intentionally not reconstructed from the cursor alone.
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
    thread.awaiting.actionable_for(handle).is_actionable()
}
