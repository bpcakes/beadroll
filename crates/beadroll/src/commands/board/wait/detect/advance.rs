use beadroll_core::board::{
    BoardAncestry, BoardCaller, BoardCursor, BoardInboxDelta, BoardProjection, Digest128,
    PlacedKind, RetractState, ThreadDeliveryDelta,
};
use beadroll_core::id::EventId;

use super::super::cursor_codec::{BoardWatchState, WatchedThreadState};
use super::{MessageAdvance, RetractionFrontier, WatchAdvance};

#[derive(Clone, Copy, PartialEq, Eq)]
enum ApplyMode {
    InMemory,
    OnDiskMonotonic,
}

pub(in super::super) fn apply_watch_advance(
    state: &mut BoardWatchState,
    projection: &BoardProjection,
    caller: &BoardCaller,
    advance: &WatchAdvance,
    now_ms: u64,
) {
    apply_watch_advance_inner(
        ApplyMode::InMemory,
        state,
        projection,
        caller,
        advance,
        now_ms,
    );
}

pub(in super::super) fn apply_watch_advance_monotonic(
    state: &mut BoardWatchState,
    projection: &BoardProjection,
    caller: &BoardCaller,
    advance: &WatchAdvance,
    now_ms: u64,
) {
    apply_watch_advance_inner(
        ApplyMode::OnDiskMonotonic,
        state,
        projection,
        caller,
        advance,
        now_ms,
    );
}

pub(in super::super) fn apply_owned_active_sync_in_memory(
    state: &mut BoardWatchState,
    projection: &BoardProjection,
    thread_uid: EventId,
    items: &[RetractionFrontier],
) {
    apply_owned_active_sync(ApplyMode::InMemory, state, projection, thread_uid, items);
}

pub(in super::super) fn apply_owned_active_sync_monotonic(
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

fn apply_watch_advance_inner(
    mode: ApplyMode,
    state: &mut BoardWatchState,
    projection: &BoardProjection,
    caller: &BoardCaller,
    advance: &WatchAdvance,
    now_ms: u64,
) {
    let ancestry = projection.ancestry();
    let delivery = DeliveryCtx {
        projection,
        caller,
        now_ms,
    };
    match advance {
        WatchAdvance::Message(msg) => apply_message_advance(mode, state, &delivery, msg),
        WatchAdvance::Await {
            thread_uid,
            op_delivery,
            awaiting,
            initial_thread_state,
        } => {
            delivery.apply_opt(&mut state.cursor, *thread_uid, *op_delivery);
            update_or_insert_thread(state, *thread_uid, initial_thread_state.as_ref(), |tc| {
                if let Some((op_id, _)) = op_delivery {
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
            compound_escalate_op,
            kind,
            kind_winner_id,
            kind_frontier,
            initial_thread_state,
        } => {
            delivery.apply_opt(&mut state.cursor, *thread_uid, *op_delivery);
            update_or_insert_thread(state, *thread_uid, initial_thread_state.as_ref(), |tc| {
                if let Some(op_id) = compound_escalate_op {
                    tc.delivered_escalate_ops.insert(*op_id);
                }
                if mode == ApplyMode::InMemory
                    || should_advance_frontier(ancestry, &tc.kind_frontier, kind_frontier)
                {
                    tc.kind = kind.clone();
                    tc.kind_winner_id = *kind_winner_id;
                    tc.kind_frontier = kind_frontier.clone();
                }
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
            delivery.apply(
                &mut state.cursor,
                *thread_uid,
                message.msg_uid,
                *ancestry_digest,
            );
            message.apply(mode, state, ancestry, *thread_uid, RetractState::Active);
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
    delivery: &DeliveryCtx<'_>,
    advance: &MessageAdvance,
) {
    let message = &advance.message;
    delivery.apply(
        &mut state.cursor,
        advance.thread_uid,
        message.msg_uid,
        advance.ancestry_digest,
    );
    update_or_insert_thread(
        state,
        advance.thread_uid,
        advance.initial_thread_state.as_ref(),
        |tc| {
            let fresh = message.can_advance(mode, tc, delivery.projection.ancestry());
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
    if let Some(tc) = state.watched_threads.get_mut(&thread_uid) {
        update(tc);
    } else if let Some(init) = initial {
        state.watched_threads.insert(thread_uid, init.clone());
    }
}

struct DeliveryCtx<'a> {
    projection: &'a BoardProjection,
    caller: &'a BoardCaller,
    now_ms: u64,
}

impl DeliveryCtx<'_> {
    fn apply_opt(
        &self,
        cursor: &mut BoardCursor,
        thread_uid: EventId,
        op_delivery: Option<(EventId, Digest128)>,
    ) {
        if let Some((op_id, digest)) = op_delivery {
            self.apply(cursor, thread_uid, op_id, digest);
        }
    }

    fn apply(
        &self,
        cursor: &mut BoardCursor,
        thread_uid: EventId,
        event_id: EventId,
        digest: Digest128,
    ) {
        let mut delta = BoardInboxDelta::default();
        delta.threads.insert(
            thread_uid,
            ThreadDeliveryDelta {
                delivered_events: vec![(event_id, digest)],
            },
        );
        cursor.apply_delivery_delta(self.projection, self.caller, &delta, self.now_ms);
    }
}
