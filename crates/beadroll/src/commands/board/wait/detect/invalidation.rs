use beadroll_core::board::{
    AwaitKindTag, BoardMessage, DEFAULT_THREAD_KIND, Digest128, InboxPriority,
};
use beadroll_core::id::EventId;

use super::super::cursor_codec::{WaitFilter, WatchedThreadState};
use super::diff::{Emitted, SeedState, StandaloneEmitted, ThreadScan};
use super::{CollectedBoard, SilentOpDelivery, WatchAdvance, WatchEventPayload};

pub(super) fn collect_retractions(scan: &ThreadScan<'_>, out: &mut CollectedBoard) {
    let Some(prev_state) = scan.prev else {
        return;
    };
    let mut retracted: Vec<(EventId, EventId)> = Vec::new();
    for &msg_uid in &scan.thread.message_order {
        let Some(msg) = scan.input.projection.message(msg_uid) else {
            continue;
        };
        if !msg.is_retracted() || prev_state.retracted_messages.contains(&msg_uid) {
            continue;
        }
        let was_visible = prev_state.known_active_messages.contains(&msg_uid)
            || (msg.is_root() && !prev_state.root_retracted);
        if !was_visible {
            continue;
        }
        let op_id = msg.retract_winner().map_or(msg_uid, |(id, _)| id);
        retracted.push((op_id, msg_uid));
    }
    retracted.sort_unstable();
    let priority = scan.thread_priority();
    for (op_id, msg_uid) in retracted {
        let Some(msg) = scan.input.projection.message(msg_uid) else {
            continue;
        };
        let id = scan
            .input
            .projection
            .message_short_id(scan.input.prefix, msg_uid)
            .unwrap_or_else(|| msg_uid.to_string());
        let winner = msg.retract_winner();
        let payload = WatchEventPayload::Retract {
            msg_uid,
            id,
            is_root: msg.is_root(),
            author: msg.actor.name.clone(),
            op_uid: winner.map(|(uid, _)| uid),
            by: winner.map(|(_, h)| h.by.clone()),
            at_ms: winner.map(|(_, h)| h.at_ms),
            reason: winner.and_then(|(_, h)| h.reason.clone()),
        };
        let advance = WatchAdvance::Retract {
            thread_uid: scan.thread.uid,
            msg_uid,
            is_root: msg.is_root(),
            op_uid: winner.map(|(uid, _)| uid),
        };
        scan.push_event(out, payload, advance, priority, op_id);
    }
}

pub(super) fn collect_state_diffs(
    scan: &mut ThreadScan<'_>,
    standalone: StandaloneEmitted,
    out: &mut CollectedBoard,
) {
    let Some(prev_state) = scan.prev else {
        maybe_emit_new_thread_self_await(scan, standalone, out);
        return;
    };
    if standalone.escalate == Emitted::No {
        maybe_emit_escalate_diff(scan, prev_state, out);
    }
    maybe_emit_status_diff(scan, prev_state, out);
    if standalone.await_change == Emitted::No {
        maybe_emit_await_diff(scan, prev_state, out);
    }
}

fn maybe_emit_new_thread_self_await(
    scan: &mut ThreadScan<'_>,
    standalone: StandaloneEmitted,
    out: &mut CollectedBoard,
) {
    if *scan.input.filter != WaitFilter::Inbox
        || scan.seed != SeedState::NeedsSeed
        || standalone.await_change != Emitted::No
        || !scan.curr.awaiting.caller_actionable
    {
        return;
    }
    let initial_thread_state = scan.take_initial();
    let attribution = if scan.thread.await_ops.len() == 1 && !scan.curr.root_retracted {
        scan.thread
            .await_ops
            .first()
            .map(|op| (op.event_id, op.actor.name.clone(), op.at_ms))
    } else {
        None
    };
    let op_uid = attribution.as_ref().map(|(id, _, _)| *id);
    let payload = WatchEventPayload::Await {
        previous_awaiting: Vec::new(),
        previous_caller_actionable: false,
        requesters: scan.curr.awaiting.caller_requesters.clone(),
        op_uid,
        by: attribution.as_ref().map(|(_, by, _)| by.clone()),
        at_ms: attribution.as_ref().map(|(_, _, ts)| *ts),
    };
    let advance = WatchAdvance::Await {
        thread_uid: scan.thread.uid,
        op_delivery: None,
        awaiting: scan.curr.awaiting.clone(),
        initial_thread_state,
    };
    scan.push_event(
        out,
        payload,
        advance,
        InboxPriority::AwaitingYou,
        op_uid.unwrap_or(scan.thread.uid),
    );
}

fn maybe_emit_escalate_diff(
    scan: &ThreadScan<'_>,
    prev_state: &WatchedThreadState,
    out: &mut CollectedBoard,
) {
    if scan.curr.kind == prev_state.kind && scan.curr.kind_winner_id == prev_state.kind_winner_id {
        return;
    }
    let winner = scan.thread.kind_winner();
    let op_uid = winner.map(|(id, _)| id);
    let payload = WatchEventPayload::Escalate {
        previous_kind: prev_state.kind.clone(),
        op_uid,
        by: winner.map(|(_, h)| h.by.clone()),
        at_ms: winner.map(|(_, h)| h.at_ms),
    };
    let advance = WatchAdvance::Escalate {
        thread_uid: scan.thread.uid,
        op_delivery: None,
        compound_escalate_op: None,
        kind: scan.curr.kind.clone(),
        kind_winner_id: scan.curr.kind_winner_id,
        initial_thread_state: None,
    };
    let priority = scan.thread_priority();
    scan.push_event(
        out,
        payload,
        advance,
        priority,
        op_uid.unwrap_or(scan.thread.uid),
    );
}

fn maybe_emit_status_diff(
    scan: &ThreadScan<'_>,
    prev_state: &WatchedThreadState,
    out: &mut CollectedBoard,
) {
    if scan.curr.status == prev_state.status
        && scan.curr.status_winner_id == prev_state.status_winner_id
    {
        return;
    }
    let winner = scan.thread.status_winner();
    let op_uid = winner.map(|(id, _)| id);
    let payload = WatchEventPayload::Status {
        previous_status: prev_state.status,
        op_uid,
        by: winner.map(|(_, h)| h.by.clone()),
        at_ms: winner.map(|(_, h)| h.at_ms),
        reason: winner.and_then(|(_, h)| h.reason.clone()),
    };
    let advance = WatchAdvance::Status {
        thread_uid: scan.thread.uid,
        status: scan.curr.status,
        status_winner_id: scan.curr.status_winner_id,
        initial_thread_state: None,
    };
    let priority = scan.thread_priority();
    scan.push_event(
        out,
        payload,
        advance,
        priority,
        op_uid.unwrap_or(scan.thread.uid),
    );
}

fn maybe_emit_await_diff(
    scan: &ThreadScan<'_>,
    prev_state: &WatchedThreadState,
    out: &mut CollectedBoard,
) {
    if scan.curr.awaiting.same_state(&prev_state.awaiting) {
        return;
    }
    let attribution = attribute_await_change(scan, prev_state);
    let op_uid = attribution.as_ref().map(|(id, _, _)| *id);
    let payload = WatchEventPayload::Await {
        previous_awaiting: prev_state.awaiting.actionable_handles.clone(),
        previous_caller_actionable: prev_state.awaiting.caller_actionable,
        requesters: scan.curr.awaiting.caller_requesters.clone(),
        op_uid,
        by: attribution.as_ref().map(|(_, by, _)| by.clone()),
        at_ms: attribution.as_ref().map(|(_, _, ts)| *ts),
    };
    let advance = WatchAdvance::Await {
        thread_uid: scan.thread.uid,
        op_delivery: None,
        awaiting: scan.curr.awaiting.clone(),
        initial_thread_state: None,
    };
    let priority = if scan.curr.awaiting.caller_actionable || prev_state.awaiting.caller_actionable
    {
        InboxPriority::AwaitingYou
    } else {
        scan.thread_priority()
    };
    scan.push_event(
        out,
        payload,
        advance,
        priority,
        op_uid.unwrap_or(scan.thread.uid),
    );
}

/// Attribute a synthetic awaiting transition to its unique causal operation (either a single new
/// `await_op` or a single retraction/restoration affecting an awaiting-originating message or the
/// thread root). Omit optional attribution when multiple concurrent causes contributed.
fn attribute_await_change(
    scan: &ThreadScan<'_>,
    prev_state: &WatchedThreadState,
) -> Option<(EventId, String, u64)> {
    let prev_frontier = &prev_state.awaiting.await_frontier;
    let covered = |id: EventId| {
        prev_frontier
            .iter()
            .any(|&head| scan.ancestry.reaches_or_eq(head, id))
    };

    let new_ops: Vec<(EventId, String, u64)> = scan
        .thread
        .await_ops
        .iter()
        .filter(|op| !covered(op.event_id))
        .map(|op| (op.event_id, op.actor.name.clone(), op.at_ms))
        .collect();

    let mut retract_causes: Vec<(EventId, String, u64)> = Vec::new();
    for &msg_uid in prev_state
        .retracted_messages
        .symmetric_difference(&scan.curr.retracted_messages)
    {
        let affects_await = msg_uid == scan.thread.uid
            || scan
                .thread
                .await_ops
                .iter()
                .any(|op| op.event_id == msg_uid);
        if affects_await
            && let Some((uid, head)) = scan
                .input
                .projection
                .message(msg_uid)
                .and_then(BoardMessage::retract_winner)
        {
            retract_causes.push((uid, head.by.clone(), head.at_ms));
        }
    }

    match (new_ops.len(), retract_causes.len()) {
        (1, 0) => new_ops.into_iter().next(),
        (0, 1) => retract_causes.into_iter().next(),
        _ => None,
    }
}

pub(super) fn emit_standalone_await(
    scan: &mut ThreadScan<'_>,
    op_idx: usize,
    tag: AwaitKindTag,
    priority: InboxPriority,
    emitted: &mut StandaloneEmitted,
    out: &mut CollectedBoard,
) {
    let Some(op) = scan.thread.await_ops.get(op_idx) else {
        return;
    };
    let Some(digest) = scan.ancestry.ancestry_digest(op.event_id) else {
        return;
    };
    let previous_kind = scan
        .prev
        .map_or_else(|| DEFAULT_THREAD_KIND.to_owned(), |p| p.kind.clone());
    let (previous_awaiting, previous_caller_actionable) = match scan.prev {
        Some(p) => (
            p.awaiting.actionable_handles.clone(),
            p.awaiting.caller_actionable,
        ),
        None => (Vec::new(), false),
    };

    let op_id = op.event_id;
    let by = op.actor.name.clone();
    let at_ms = op.at_ms;
    let push_escalate = |scan: &mut ThreadScan<'_>,
                         op_delivery: Option<(EventId, Digest128)>,
                         compound_escalate_op: Option<EventId>,
                         initial_thread_state: Option<WatchedThreadState>,
                         out: &mut CollectedBoard| {
        let payload = WatchEventPayload::Escalate {
            previous_kind: previous_kind.clone(),
            op_uid: Some(op_id),
            by: Some(by.clone()),
            at_ms: Some(at_ms),
        };
        let advance = WatchAdvance::Escalate {
            thread_uid: scan.thread.uid,
            op_delivery,
            compound_escalate_op,
            kind: scan.curr.kind.clone(),
            kind_winner_id: scan.curr.kind_winner_id,
            initial_thread_state,
        };
        scan.push_event(out, payload, advance, priority, op_id);
    };
    let push_await = |scan: &mut ThreadScan<'_>, out: &mut CollectedBoard| {
        let initial_thread_state = scan.take_initial();
        let payload = WatchEventPayload::Await {
            previous_awaiting: previous_awaiting.clone(),
            previous_caller_actionable,
            requesters: scan.curr.awaiting.caller_requesters.clone(),
            op_uid: Some(op_id),
            by: Some(by.clone()),
            at_ms: Some(at_ms),
        };
        let advance = WatchAdvance::Await {
            thread_uid: scan.thread.uid,
            op_delivery: Some((op_id, digest)),
            awaiting: scan.curr.awaiting.clone(),
            initial_thread_state,
        };
        scan.push_event(out, payload, advance, InboxPriority::AwaitingYou, op_id);
    };

    let already_escalated = scan
        .prev
        .is_some_and(|p| p.delivered_escalate_ops.contains(&op_id));
    match tag {
        AwaitKindTag::Escalated => {
            emitted.escalate = Emitted::Yes;
            if already_escalated {
                out.silent_op_deliveries.push(SilentOpDelivery {
                    thread_uid: scan.thread.uid,
                    op_id,
                    ancestry_digest: digest,
                });
            } else {
                let init = scan.take_initial();
                push_escalate(scan, Some((op_id, digest)), None, init, out);
            }
        }
        AwaitKindTag::AwaitAdded => {
            emitted.await_change = Emitted::Yes;
            push_await(scan, out);
        }
        AwaitKindTag::AwaitAndEscalate => {
            emitted.escalate = Emitted::Yes;
            emitted.await_change = Emitted::Yes;
            if !already_escalated {
                // Defer op_delivery until the second (Await) line flushes so an interruption
                // between the two lines never acknowledges the unflushed Await event.
                let init = scan.take_initial_for_compound_escalate(op_id);
                push_escalate(scan, None, Some(op_id), init, out);
            }
            push_await(scan, out);
        }
    }
}
