use beadroll_core::board::{AwaitOpKind, DEFAULT_THREAD_KIND, InboxPriority};
use beadroll_core::id::EventId;

use super::super::cursor_codec::{WaitFilter, WatchedThreadState};
use super::diff::{Emitted, SeedState, StandaloneEmitted, ThreadScan, caller_participated};
use super::{CollectedBoard, WatchAdvance, WatchEventPayload, is_event_unseen};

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
        };
        scan.push_event(out, payload, advance, priority, op_id);
    }
}

pub(super) fn collect_inbox_standalone_awaits(
    scan: &mut ThreadScan<'_>,
    out: &mut CollectedBoard,
) -> StandaloneEmitted {
    let mut unseen_await_op: Option<(EventId, String, u64)> = None;
    let mut unseen_escalate_op: Option<(EventId, String, u64)> = None;
    let participated = caller_participated(scan.input.projection, scan.thread, scan.input.caller);

    for op in &scan.thread.await_ops {
        if scan.input.caller.owns(&op.actor)
            || !is_event_unseen(
                &scan.state.cursor,
                scan.coverage,
                scan.ancestry,
                scan.thread.uid,
                op.event_id,
            )
        {
            continue;
        }
        let AwaitOpKind::ThreadAwait {
            await_add, kind, ..
        } = &op.kind
        else {
            continue;
        };
        let newly_awaiting = await_add.iter().any(|h| h == scan.input.caller.handle())
            && scan
                .thread
                .awaiting
                .explicit
                .get(scan.input.caller.handle())
                .is_some_and(|tags| tags.contains_key(&op.event_id));
        if newly_awaiting {
            unseen_await_op = Some((op.event_id, op.actor.name.clone(), op.at_ms));
        }
        let escalating = kind.is_some()
            && scan.thread.kind_heads.contains_key(&op.event_id)
            && (participated || scan.curr.awaiting.caller_actionable);
        if escalating {
            unseen_escalate_op = Some((op.event_id, op.actor.name.clone(), op.at_ms));
        }
    }

    let mut emitted = StandaloneEmitted {
        escalate: Emitted::No,
        await_change: Emitted::No,
    };

    if let Some((op_id, by, at_ms)) = unseen_escalate_op
        && let Some(digest) = scan.ancestry.ancestry_digest(op_id)
    {
        emitted.escalate = Emitted::Yes;
        let initial_thread_state = scan.take_initial();
        let previous_kind = scan
            .prev
            .map_or_else(|| DEFAULT_THREAD_KIND.to_owned(), |p| p.kind.clone());
        let payload = WatchEventPayload::Escalate {
            previous_kind,
            op_uid: Some(op_id),
            by: Some(by),
            at_ms: Some(at_ms),
        };
        let advance = WatchAdvance::Escalate {
            thread_uid: scan.thread.uid,
            op_delivery: Some((op_id, digest)),
            kind: scan.curr.kind.clone(),
            kind_winner_id: scan.curr.kind_winner_id,
            initial_thread_state,
        };
        let priority = scan.thread_priority();
        scan.push_event(out, payload, advance, priority, op_id);
    }

    if let Some((op_id, by, at_ms)) = unseen_await_op
        && let Some(digest) = scan.ancestry.ancestry_digest(op_id)
    {
        emitted.await_change = Emitted::Yes;
        let initial_thread_state = scan.take_initial();
        let (previous_awaiting, previous_caller_actionable) = match scan.prev {
            Some(p) => (
                p.awaiting.actionable_handles.clone(),
                p.awaiting.caller_actionable,
            ),
            None => (Vec::new(), false),
        };
        let payload = WatchEventPayload::Await {
            previous_awaiting,
            previous_caller_actionable,
            requesters: scan.curr.awaiting.caller_requesters.clone(),
            op_uid: Some(op_id),
            by: Some(by),
            at_ms: Some(at_ms),
        };
        let advance = WatchAdvance::Await {
            thread_uid: scan.thread.uid,
            op_delivery: Some((op_id, digest)),
            awaiting: scan.curr.awaiting.clone(),
            initial_thread_state,
        };
        scan.push_event(out, payload, advance, InboxPriority::AwaitingYou, op_id);
    }

    emitted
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
    let last_op = scan.thread.await_ops.last();
    let op_uid = last_op.map(|op| op.event_id);
    let payload = WatchEventPayload::Await {
        previous_awaiting: Vec::new(),
        previous_caller_actionable: false,
        requesters: scan.curr.awaiting.caller_requesters.clone(),
        op_uid,
        by: last_op.map(|op| op.actor.name.clone()),
        at_ms: last_op.map(|op| op.at_ms),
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
    if scan.curr.awaiting == prev_state.awaiting {
        return;
    }
    let last_op = scan.thread.await_ops.last();
    let op_uid = last_op.map(|op| op.event_id);
    let payload = WatchEventPayload::Await {
        previous_awaiting: prev_state.awaiting.actionable_handles.clone(),
        previous_caller_actionable: prev_state.awaiting.caller_actionable,
        requesters: scan.curr.awaiting.caller_requesters.clone(),
        op_uid,
        by: last_op.map(|op| op.actor.name.clone()),
        at_ms: last_op.map(|op| op.at_ms),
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
