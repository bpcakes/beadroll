use crate::board::{AwaitKindTag, AwaitOpRecord, BoardMessage, Digest128, InboxPriority};
use crate::id::EventId;

use super::super::cursor_codec::{WaitFilter, WatchedThreadState};
use super::diff::{Emitted, SeedState, StandaloneEmitted, ThreadInvolvement, ThreadScan};
use super::{CollectedBoard, RetractionFrontier, WatchAdvance, WatchEventPayload};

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
            || (msg.is_root()
                && !prev_state.root_retracted
                && (*scan.input.filter != WaitFilter::InboxMine
                    || !prev_state.known_active_messages.is_empty()
                    || prev_state.awaiting.caller_actionable));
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
        let winner = msg.retract_winner();
        let payload = WatchEventPayload::Retract {
            msg_uid,
            id: scan.message_id(msg_uid),
            is_root: msg.is_root(),
            author: msg.actor.name.clone(),
            op_uid: winner.map(|(uid, _)| uid),
            by: winner.map(|(_, h)| h.by.clone()),
            at_ms: winner.map(|(_, h)| h.at_ms),
            reason: winner.and_then(|(_, h)| h.reason.clone()),
        };
        let advance = WatchAdvance::Retract {
            thread_uid: scan.thread.uid,
            message: RetractionFrontier::from(msg),
        };
        scan.push_event(out, payload, advance, priority, op_id);
    }
}

pub(super) fn collect_state_diffs(
    scan: &mut ThreadScan<'_>,
    standalone: StandaloneEmitted,
    involvement: ThreadInvolvement,
    out: &mut CollectedBoard,
) {
    let Some(prev_state) = scan.prev else {
        maybe_emit_new_thread_self_await(scan, standalone, out);
        return;
    };
    if involvement == ThreadInvolvement::Ended {
        record_silent_ended_state_diffs(scan, prev_state, standalone, out);
        return;
    }
    if standalone.escalate == Emitted::No {
        maybe_emit_escalate_diff(scan, prev_state, out);
    }
    maybe_emit_status_diff(scan, prev_state, out);
    if standalone.await_change == Emitted::No {
        maybe_emit_await_diff(scan, prev_state, out);
    }
}

fn record_silent_ended_state_diffs(
    scan: &mut ThreadScan<'_>,
    prev_state: &WatchedThreadState,
    standalone: StandaloneEmitted,
    out: &mut CollectedBoard,
) {
    if standalone.escalate == Emitted::No
        && (scan.curr.kind != prev_state.kind
            || scan.curr.kind_winner_id != prev_state.kind_winner_id
            || scan.curr.kind_frontier != prev_state.kind_frontier)
    {
        let delivered_escalate_ops: Vec<(EventId, Digest128)> = scan
            .curr
            .kind_frontier
            .iter()
            .copied()
            .filter(|&id| id != scan.thread.uid)
            .filter_map(|id| Some((id, scan.ancestry.ancestry_digest(id)?)))
            .collect();
        out.silent_advances.push(WatchAdvance::Escalate {
            thread_uid: scan.thread.uid,
            op_delivery: None,
            delivered_escalate_ops,
            kind: scan.curr.kind.clone(),
            kind_winner_id: scan.curr.kind_winner_id,
            kind_frontier: scan.curr.kind_frontier.clone(),
            initial_thread_state: None,
        });
    }
    if scan.curr.status != prev_state.status
        || scan.curr.status_winner_id != prev_state.status_winner_id
        || scan.curr.status_frontier != prev_state.status_frontier
    {
        out.silent_advances.push(WatchAdvance::Status {
            thread_uid: scan.thread.uid,
            status: scan.curr.status,
            status_winner_id: scan.curr.status_winner_id,
            status_frontier: scan.curr.status_frontier.clone(),
            initial_thread_state: None,
        });
    }
    if standalone.await_change == Emitted::No {
        if prev_state.awaiting.caller_actionable || scan.curr.awaiting.caller_actionable {
            maybe_emit_await_diff(scan, prev_state, out);
        } else if !scan.curr.awaiting.same_state(&prev_state.awaiting)
            || scan.curr.awaiting.await_frontier != prev_state.awaiting.await_frontier
        {
            out.silent_advances.push(WatchAdvance::Await {
                thread_uid: scan.thread.uid,
                op_delivery: None,
                awaiting: scan.curr.awaiting.clone(),
                initial_thread_state: None,
            });
        }
    }
}

fn maybe_emit_new_thread_self_await(
    scan: &mut ThreadScan<'_>,
    standalone: StandaloneEmitted,
    out: &mut CollectedBoard,
) {
    if !scan.input.filter.is_inbox()
        || scan.seed != SeedState::NeedsSeed
        || standalone.await_change != Emitted::No
        || !scan.curr.awaiting.caller_actionable
    {
        return;
    }
    let attribution = match scan.thread.await_ops.as_slice() {
        [op] if !scan.curr.root_retracted => Some(await_attribution(op)),
        _ => None,
    };
    emit_await(scan, out, attribution, None, InboxPriority::AwaitingYou);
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
        delivered_escalate_ops: Vec::new(),
        kind: scan.curr.kind.clone(),
        kind_winner_id: scan.curr.kind_winner_id,
        kind_frontier: scan.curr.kind_frontier.clone(),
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
        status_frontier: scan.curr.status_frontier.clone(),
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
    scan: &mut ThreadScan<'_>,
    prev_state: &WatchedThreadState,
    out: &mut CollectedBoard,
) {
    if scan.curr.awaiting.same_state(&prev_state.awaiting) {
        return;
    }
    let attribution = attribute_await_change(scan, prev_state);
    let priority = if scan.curr.awaiting.caller_actionable || prev_state.awaiting.caller_actionable
    {
        InboxPriority::AwaitingYou
    } else {
        scan.thread_priority()
    };
    emit_await(scan, out, attribution, None, priority);
}

fn emit_await(
    scan: &mut ThreadScan<'_>,
    out: &mut CollectedBoard,
    attribution: Option<(EventId, String, u64)>,
    delivery_digest: Option<Digest128>,
    priority: InboxPriority,
) {
    let previous = scan.prev.map(|state| &state.awaiting);
    let (op_uid, by, at_ms) = match attribution {
        Some((id, by, at)) => (Some(id), Some(by), Some(at)),
        None => (None, None, None),
    };
    let payload = WatchEventPayload::Await {
        previous_awaiting: previous
            .map(|p| p.actionable_handles.clone())
            .unwrap_or_default(),
        previous_caller_actionable: previous.is_some_and(|p| p.caller_actionable),
        requesters: scan.curr.awaiting.caller_requesters.clone(),
        op_uid,
        by,
        at_ms,
    };
    let advance = WatchAdvance::Await {
        thread_uid: scan.thread.uid,
        op_delivery: op_uid.zip(delivery_digest),
        awaiting: scan.curr.awaiting.clone(),
        initial_thread_state: scan.take_initial(),
    };
    scan.push_event(
        out,
        payload,
        advance,
        priority,
        op_uid.unwrap_or(scan.thread.uid),
    );
}

fn await_attribution(op: &AwaitOpRecord) -> (EventId, String, u64) {
    (op.event_id, op.actor.name.clone(), op.at_ms)
}

/// Attribute a transition only when one await operation or retraction change explains it.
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

    let new_ops = scan
        .thread
        .await_ops
        .iter()
        .filter(|op| !covered(op.event_id))
        .map(await_attribution);
    let retract_causes = retract_attribution_causes(scan, prev_state);
    let mut causes = new_ops.chain(retract_causes);
    let first = causes.next()?;
    causes.next().is_none().then_some(first)
}

fn retract_attribution_causes(
    scan: &ThreadScan<'_>,
    prev_state: &WatchedThreadState,
) -> Vec<(EventId, String, u64)> {
    let prev_frontier = &prev_state.awaiting.await_frontier;
    if prev_frontier.is_empty() {
        if *scan.input.filter == WaitFilter::InboxMine {
            return Vec::new();
        }
        return prev_state
            .retracted_messages
            .symmetric_difference(&scan.curr.retracted_messages)
            .copied()
            .filter(|&uid| {
                uid == scan.thread.uid || scan.thread.await_ops.iter().any(|op| op.event_id == uid)
            })
            .filter_map(|uid| scan.input.projection.message(uid))
            .filter_map(BoardMessage::retract_winner)
            .map(|(uid, head)| (uid, head.by.clone(), head.at_ms))
            .collect();
    }
    let covered = |id: EventId| {
        prev_frontier
            .iter()
            .any(|&head| scan.ancestry.reaches_or_eq(head, id))
    };
    scan.thread
        .message_order
        .iter()
        .copied()
        .filter(|&uid| uid == scan.thread.uid || scan.thread.await_op(uid).is_some())
        .filter_map(|uid| scan.input.projection.message(uid))
        .flat_map(|msg| {
            msg.retract_heads
                .iter()
                .filter(|&(&op_id, _)| !covered(op_id))
                .map(|(&op_id, head)| (op_id, head.by.clone(), head.at_ms))
        })
        .collect()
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
    let op_id = op.event_id;
    let previous_kind = match tag {
        AwaitKindTag::AwaitAdded => None,
        _ => scan.step_escalation(op_id),
    };
    if previous_kind.is_some() || tag == AwaitKindTag::AwaitAndEscalate {
        emitted.escalate = Emitted::Yes;
    }
    if let Some(previous_kind) = previous_kind {
        // An ask cleared by a reply can become visible after this escalation is delivered.
        let asks_caller = op.is_standalone_ask_for(scan.input.caller.handle());
        let delivered_escalate_ops = asks_caller.then_some((op_id, digest)).into_iter().collect();
        let mut initial_thread_state = scan.take_initial();
        if tag == AwaitKindTag::AwaitAndEscalate
            && let Some(init) = &mut initial_thread_state
        {
            // The ask is acknowledged by the following line.
            init.awaiting = Default::default();
        }
        let payload = WatchEventPayload::Escalate {
            previous_kind,
            op_uid: Some(op_id),
            by: Some(op.actor.name.clone()),
            at_ms: Some(op.at_ms),
        };
        let advance = WatchAdvance::Escalate {
            thread_uid: scan.thread.uid,
            op_delivery: (!asks_caller).then_some((op_id, digest)),
            delivered_escalate_ops,
            kind: scan.curr.kind.clone(),
            kind_winner_id: scan.curr.kind_winner_id,
            kind_frontier: scan.curr.kind_frontier.clone(),
            initial_thread_state,
        };
        scan.push_event(out, payload, advance, priority, op_id);
    }
    if tag != AwaitKindTag::Escalated {
        emitted.await_change = Emitted::Yes;
        emit_await(
            scan,
            out,
            Some(await_attribution(op)),
            Some(digest),
            InboxPriority::AwaitingYou,
        );
    }
}
