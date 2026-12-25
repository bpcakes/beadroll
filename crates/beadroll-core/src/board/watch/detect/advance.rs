use crate::board::{
    BoardAncestry, BoardCaller, BoardInboxDelta, BoardProjection, Digest128, PlacedKind,
    RetractState,
};
use crate::id::EventId;

use super::super::cursor_codec::{BoardWatchState, WatchedThreadState};
use super::{MessageAdvance, RetractionFrontier, WatchAdvance};

#[derive(Clone, Copy, PartialEq, Eq)]
enum ApplyMode {
    InMemory,
    OnDiskMonotonic,
}

pub fn apply_watch_advance(
    state: &mut BoardWatchState,
    projection: &BoardProjection,
    caller: &BoardCaller,
    advance: &WatchAdvance,
    now_ms: u64,
) {
    apply_watch_advances(
        ApplyMode::InMemory,
        state,
        projection,
        caller,
        std::slice::from_ref(advance),
        now_ms,
    );
}

pub fn apply_watch_advances_monotonic(
    state: &mut BoardWatchState,
    projection: &BoardProjection,
    caller: &BoardCaller,
    advances: &[WatchAdvance],
    now_ms: u64,
) {
    apply_watch_advances(
        ApplyMode::OnDiskMonotonic,
        state,
        projection,
        caller,
        advances,
        now_ms,
    );
}

pub fn apply_owned_active_sync_in_memory(
    state: &mut BoardWatchState,
    projection: &BoardProjection,
    thread_uid: EventId,
    items: &[RetractionFrontier],
) {
    apply_owned_active_sync(ApplyMode::InMemory, state, projection, thread_uid, items);
}

pub fn apply_owned_active_sync_monotonic(
    state: &mut BoardWatchState,
    projection: &BoardProjection,
    thread_uid: EventId,
    items: &[RetractionFrontier],
) {
    apply_owned_active_sync(
        ApplyMode::OnDiskMonotonic,
        state,
        projection,
        thread_uid,
        items,
    );
}

fn apply_watch_advances(
    mode: ApplyMode,
    state: &mut BoardWatchState,
    projection: &BoardProjection,
    caller: &BoardCaller,
    advances: &[WatchAdvance],
    now_ms: u64,
) {
    // Visibility changes are ordered. Cursor coverage is verified once per flushed batch.
    let mut delta = BoardInboxDelta::default();
    for advance in advances {
        apply_thread_advance(mode, state, projection.ancestry(), advance, &mut delta);
    }
    if !delta.is_empty() {
        state
            .cursor
            .apply_delivery_delta(projection, caller, &delta, now_ms);
    }
}

fn record_delivery(
    delta: &mut BoardInboxDelta,
    thread_uid: EventId,
    item: Option<(EventId, Digest128)>,
) {
    if let Some(item) = item {
        delta
            .threads
            .entry(thread_uid)
            .or_default()
            .delivered_events
            .push(item);
    }
}

fn apply_thread_advance(
    mode: ApplyMode,
    state: &mut BoardWatchState,
    ancestry: &BoardAncestry,
    advance: &WatchAdvance,
    delta: &mut BoardInboxDelta,
) {
    match advance {
        WatchAdvance::Message(msg) => {
            let receipt = (msg.message.msg_uid, msg.ancestry_digest);
            record_delivery(delta, msg.thread_uid, Some(receipt));
            apply_message_advance(mode, state, ancestry, msg);
        }
        WatchAdvance::Await {
            thread_uid,
            op_delivery,
            awaiting,
            initial_thread_state,
        } => {
            record_delivery(delta, *thread_uid, *op_delivery);
            update_or_insert_thread(state, *thread_uid, initial_thread_state.as_ref(), |tc| {
                if let Some((op_id, digest)) = op_delivery
                    && tc.delivered_escalation(*op_id, *digest)
                {
                    tc.delivered_escalate_ops.remove(op_id);
                }
                if mode == ApplyMode::InMemory
                    || should_advance_frontier(
                        ancestry,
                        &tc.awaiting.await_frontier,
                        &awaiting.await_frontier,
                    )
                {
                    tc.awaiting = awaiting.clone();
                }
            });
        }
        WatchAdvance::Escalate {
            thread_uid,
            op_delivery,
            delivered_escalate_ops,
            kind,
            kind_winner_id,
            kind_frontier,
            initial_thread_state,
        } => {
            record_delivery(delta, *thread_uid, *op_delivery);
            update_or_insert_thread(state, *thread_uid, initial_thread_state.as_ref(), |tc| {
                apply_escalate_state(
                    mode,
                    tc,
                    ancestry,
                    delivered_escalate_ops,
                    kind,
                    *kind_winner_id,
                    kind_frontier,
                );
            });
        }
        WatchAdvance::Status {
            thread_uid,
            status,
            status_winner_id,
            status_frontier,
            initial_thread_state,
        } => {
            update_or_insert_thread(state, *thread_uid, initial_thread_state.as_ref(), |tc| {
                if mode == ApplyMode::InMemory
                    || should_advance_frontier(ancestry, &tc.status_frontier, status_frontier)
                {
                    tc.status = *status;
                    tc.status_winner_id = *status_winner_id;
                    tc.status_frontier = status_frontier.clone();
                }
            });
        }
        WatchAdvance::Retract {
            thread_uid,
            message,
        } => {
            message.apply(mode, state, ancestry, *thread_uid, RetractState::Retracted);
        }
        WatchAdvance::Restore {
            thread_uid,
            message,
            ancestry_digest,
        } => {
            let receipt = (message.msg_uid, *ancestry_digest);
            record_delivery(delta, *thread_uid, Some(receipt));
            message.apply(mode, state, ancestry, *thread_uid, RetractState::Active);
        }
        WatchAdvance::SuppressedRestore {
            thread_uid,
            message,
        } => {
            message.clear_suppressed_retraction(mode, state, ancestry, *thread_uid);
        }
    }
}

fn apply_escalate_state(
    mode: ApplyMode,
    tc: &mut WatchedThreadState,
    ancestry: &BoardAncestry,
    delivered_escalate_ops: &[(EventId, Digest128)],
    kind: &str,
    kind_winner_id: Option<EventId>,
    kind_frontier: &[EventId],
) {
    let mut valid_receipts: Vec<(EventId, Digest128)> =
        Vec::with_capacity(delivered_escalate_ops.len());
    let mut any_stale = false;
    for &(id, digest) in delivered_escalate_ops {
        if ancestry.ancestry_digest(id) == Some(digest) {
            valid_receipts.push((id, digest));
        } else {
            any_stale = true;
        }
    }
    if any_stale && valid_receipts.is_empty() {
        // A stale receipt still seeds visibility for later replies in the batch.
        return;
    }
    if !any_stale {
        if mode == ApplyMode::InMemory
            || should_advance_frontier(ancestry, &tc.kind_frontier, kind_frontier)
        {
            tc.kind = kind.to_owned();
            tc.kind_winner_id = kind_winner_id;
            if tc.kind_frontier != kind_frontier {
                tc.delivered_escalate_ops
                    .retain(|id, _| kind_frontier.binary_search(id).is_ok());
                tc.kind_frontier = kind_frontier.to_vec();
            }
        }
        for (op_id, digest) in valid_receipts {
            if tc.kind_frontier.binary_search(&op_id).is_ok() {
                tc.delivered_escalate_ops.insert(op_id, Some(digest));
            }
        }
        return;
    }
    // Partial staleness (e.g., one concurrent escalation was replaced under the same ID before
    // disk persistence): keep valid receipts without installing stale register state so the
    // replaced head still surfaces while unchanged heads stay suppressed.
    let valid_ids: Vec<EventId> = valid_receipts.iter().map(|&(id, _)| id).collect();
    if mode != ApplyMode::InMemory
        && !should_advance_frontier(ancestry, &tc.kind_frontier, &valid_ids)
    {
        return;
    }
    if let Some(winner) = kind_winner_id
        && valid_ids.binary_search(&winner).is_ok()
        && tc
            .kind_frontier
            .iter()
            .all(|&ex| valid_ids.iter().any(|&inc| ancestry.reaches_or_eq(inc, ex)))
    {
        tc.kind = kind.to_owned();
        tc.kind_winner_id = Some(winner);
        tc.delivered_escalate_ops
            .retain(|id, _| valid_ids.binary_search(id).is_ok());
        tc.kind_frontier = valid_ids;
    }
    for (op_id, digest) in valid_receipts {
        let superseded = tc
            .kind_frontier
            .iter()
            .any(|&ex| ex != op_id && ancestry.reaches_or_eq(ex, op_id));
        if !superseded {
            tc.delivered_escalate_ops.insert(op_id, Some(digest));
        }
    }
}

fn apply_owned_active_sync(
    mode: ApplyMode,
    state: &mut BoardWatchState,
    projection: &BoardProjection,
    thread_uid: EventId,
    items: &[RetractionFrontier],
) {
    for item in items {
        if !item.heads.is_empty() {
            item.apply(
                mode,
                state,
                projection.ancestry(),
                thread_uid,
                RetractState::Active,
            );
        } else if let Some(tc) = state.watched_threads.get_mut(&thread_uid) {
            let skip =
                mode == ApplyMode::OnDiskMonotonic && tc.retracted_messages.contains(&item.msg_uid);
            if !skip {
                tc.retracted_messages.remove(&item.msg_uid);
                tc.known_active_messages.insert(item.msg_uid);
            }
        }
    }
}

fn apply_message_advance(
    mode: ApplyMode,
    state: &mut BoardWatchState,
    ancestry: &BoardAncestry,
    advance: &MessageAdvance,
) {
    let message = &advance.message;
    update_or_insert_thread(
        state,
        advance.thread_uid,
        advance.initial_thread_state.as_ref(),
        |tc| {
            let fresh = message.can_advance(mode, tc, ancestry);
            if !fresh && tc.retracted_messages.contains(&message.msg_uid) {
                return;
            }
            message.set_visibility(tc, RetractState::Active);
            if fresh && !message.heads.is_empty() {
                tc.message_retract_frontiers
                    .insert(message.msg_uid, message.heads.clone());
            }
        },
    );
}

/// Causal head-frontier domination check shared across every register (`status`, `kind`,
/// `awaiting`, and per-message `retract_heads`). Rejects an incoming on-disk merge only when the
/// existing persisted frontier already causally dominates every head in `incoming` (meaning a
/// concurrent writer has already advanced strictly further in the DAG).
fn should_advance_frontier(
    ancestry: &BoardAncestry,
    existing: &[EventId],
    incoming: &[EventId],
) -> bool {
    if existing.is_empty()
        || existing.iter().any(|&id| {
            ancestry
                .get(id)
                .is_none_or(|ev| ev.kind != PlacedKind::Applied)
        })
    {
        return true;
    }
    if incoming.is_empty() {
        return false;
    }
    if existing == incoming {
        return true;
    }
    let existing_dominates = incoming.iter().all(|&inc_id| {
        existing
            .iter()
            .any(|&ex_id| ancestry.reaches_or_eq(ex_id, inc_id))
    });
    !existing_dominates
}

impl RetractionFrontier {
    fn apply(
        &self,
        mode: ApplyMode,
        state: &mut BoardWatchState,
        ancestry: &BoardAncestry,
        thread_uid: EventId,
        target: RetractState,
    ) {
        let Some(tc) = state.watched_threads.get_mut(&thread_uid) else {
            return;
        };
        if !self.can_advance(mode, tc, ancestry) {
            return;
        }
        if self.heads.is_empty() {
            tc.message_retract_frontiers.remove(&self.msg_uid);
        } else {
            tc.message_retract_frontiers
                .insert(self.msg_uid, self.heads.clone());
        }
        self.set_visibility(tc, target);
    }

    fn can_advance(
        &self,
        mode: ApplyMode,
        tc: &WatchedThreadState,
        ancestry: &BoardAncestry,
    ) -> bool {
        if mode == ApplyMode::InMemory {
            return true;
        }
        let existing = tc
            .message_retract_frontiers
            .get(&self.msg_uid)
            .map_or(&[][..], Vec::as_slice);
        should_advance_frontier(ancestry, existing, &self.heads)
    }

    fn clear_suppressed_retraction(
        &self,
        mode: ApplyMode,
        state: &mut BoardWatchState,
        ancestry: &BoardAncestry,
        thread_uid: EventId,
    ) {
        let Some(tc) = state.watched_threads.get_mut(&thread_uid) else {
            return;
        };
        if !self.can_advance(mode, tc, ancestry) {
            return;
        }
        if self.heads.is_empty() {
            tc.message_retract_frontiers.remove(&self.msg_uid);
        } else {
            tc.message_retract_frontiers
                .insert(self.msg_uid, self.heads.clone());
        }
        tc.retracted_messages.remove(&self.msg_uid);
        if self.is_root {
            tc.root_retracted = false;
        }
    }

    fn set_visibility(&self, tc: &mut WatchedThreadState, target: RetractState) {
        match target {
            RetractState::Retracted => {
                tc.known_active_messages.remove(&self.msg_uid);
                tc.retracted_messages.insert(self.msg_uid);
            }
            RetractState::Active => {
                tc.retracted_messages.remove(&self.msg_uid);
                tc.known_active_messages.insert(self.msg_uid);
            }
        }
        if self.is_root {
            tc.root_retracted = target == RetractState::Retracted;
        }
    }
}

fn update_or_insert_thread(
    state: &mut BoardWatchState,
    thread_uid: EventId,
    initial: Option<&WatchedThreadState>,
    update: impl FnOnce(&mut WatchedThreadState),
) {
    let tc = if let Some(seed) = initial {
        state
            .watched_threads
            .entry(thread_uid)
            .or_insert_with(|| seed.clone())
    } else if let Some(existing) = state.watched_threads.get_mut(&thread_uid) {
        existing
    } else {
        return;
    };
    update(tc);
}
