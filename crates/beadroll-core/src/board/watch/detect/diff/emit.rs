use std::collections::BTreeMap;

use crate::id::EventId;

use super::super::invalidation::emit_standalone_await;
use super::super::{
    CollectedBoard, MessageAdvance, RetractionFrontier, WatchAdvance, WatchEventPayload,
};
use super::{Emitted, StandaloneEmitted, ThreadCandidate, ThreadScan};

pub(super) fn emit_ordered_candidates(
    scan: &mut ThreadScan<'_>,
    mut candidates: BTreeMap<EventId, ThreadCandidate>,
    out: &mut CollectedBoard,
) -> StandaloneEmitted {
    let mut emitted = StandaloneEmitted {
        escalate: Emitted::No,
        await_change: Emitted::No,
    };
    if candidates.is_empty() {
        return emitted;
    }
    let ids: Vec<EventId> = candidates.keys().copied().collect();
    for event_id in scan.ancestry.poset_order(&ids) {
        let Some(candidate) = candidates.remove(&event_id) else {
            continue;
        };
        match candidate {
            ThreadCandidate::Message => emit_message(scan, event_id, out),
            ThreadCandidate::Restore => emit_restore(scan, event_id, out),
            ThreadCandidate::StandaloneAwait {
                op_idx,
                tag,
                priority,
            } => emit_standalone_await(scan, op_idx, tag, priority, &mut emitted, out),
        }
    }
    emitted
}

fn emit_message(scan: &mut ThreadScan<'_>, msg_uid: EventId, out: &mut CollectedBoard) {
    let Some(msg) = scan.input.projection.message(msg_uid) else {
        return;
    };
    let Some(digest) = scan.ancestry.ancestry_digest(msg_uid) else {
        return;
    };
    let is_inbox = scan.input.filter.is_inbox();
    let priority = scan.message_priority(msg);
    let payload = WatchEventPayload::Message {
        msg_uid,
        id: scan.message_id(msg_uid),
        is_root: msg.is_root(),
        author: msg.actor.name.clone(),
        agent: msg.actor.agent.clone(),
        project: msg.actor.project.clone(),
        at_ms: msg.at_ms,
        body: msg.body.clone(),
        mentions: msg.mentions.clone(),
        reply_to: scan.reply_to(msg),
        priority: is_inbox.then_some(priority),
    };
    let advance = WatchAdvance::Message(MessageAdvance {
        thread_uid: scan.thread.uid,
        message: RetractionFrontier::from(msg),
        ancestry_digest: digest,
        initial_thread_state: scan.take_initial(),
    });
    scan.push_event(out, payload, advance, priority, msg_uid);
}

fn emit_restore(scan: &mut ThreadScan<'_>, msg_uid: EventId, out: &mut CollectedBoard) {
    let Some(msg) = scan.input.projection.message(msg_uid) else {
        return;
    };
    let Some(digest) = scan.ancestry.ancestry_digest(msg_uid) else {
        return;
    };
    let priority = scan.message_priority(msg);
    let winner = msg.retract_winner();
    let payload = WatchEventPayload::Restore {
        msg_uid,
        id: scan.message_id(msg_uid),
        is_root: msg.is_root(),
        author: msg.actor.name.clone(),
        body: msg.body.clone(),
        mentions: msg.mentions.clone(),
        reply_to: scan.reply_to(msg),
        op_uid: winner.map(|(uid, _)| uid),
        by: winner.map(|(_, h)| h.by.clone()),
        at_ms: winner.map(|(_, h)| h.at_ms),
        reason: winner.and_then(|(_, h)| h.reason.clone()),
    };
    let advance = WatchAdvance::Restore {
        thread_uid: scan.thread.uid,
        message: RetractionFrontier::from(msg),
        ancestry_digest: digest,
    };
    scan.push_event(out, payload, advance, priority, msg_uid);
}
