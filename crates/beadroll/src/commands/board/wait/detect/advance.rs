use beadroll_core::board::{
    BoardAncestry, BoardCaller, BoardCursor, BoardInboxDelta, BoardProjection, Digest128,
    PlacedKind, ThreadDeliveryDelta,
};
use beadroll_core::id::EventId;

use super::super::cursor_codec::{BoardWatchState, WatchedThreadState};
use super::{OwnedActiveSync, WatchAdvance};

#[derive(Clone, Copy, PartialEq, Eq)]
enum ApplyMode {
    InMemory,
    OnDiskMonotonic,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MessageRole {
    Root,
    Reply,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TargetRetractState {
    Retracted,
    Active,
}

struct MessageAdvance<'a> {
    thread_uid: EventId,
    msg_uid: EventId,
    ancestry_digest: Digest128,
    retract_frontier: &'a [EventId],
    initial_thread_state: Option<&'a WatchedThreadState>,
}

struct RetractTarget<'a> {
    thread_uid: EventId,
    msg_uid: EventId,
    role: MessageRole,
    retract_frontier: &'a [EventId],
    target: TargetRetractState,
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
    items: &[OwnedActiveSync],
) {
    apply_owned_active_sync(ApplyMode::InMemory, state, projection, thread_uid, items);
}

pub(in super::super) fn apply_owned_active_sync_monotonic(
    state: &mut BoardWatchState,
    projection: &BoardProjection,
    thread_uid: EventId,
    items: &[OwnedActiveSync],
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
        WatchAdvance::Message {
            thread_uid,
            msg_uid,
            ancestry_digest,
            retract_frontier,
            initial_thread_state,
        } => apply_message_advance(
            mode,
            state,
            &delivery,
            MessageAdvance {
                thread_uid: *thread_uid,
                msg_uid: *msg_uid,
                ancestry_digest: *ancestry_digest,
                retract_frontier,
                initial_thread_state: initial_thread_state.as_ref(),
            },
        ),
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
        WatchAdvance::Retract { .. } | WatchAdvance::Restore { .. } => {
            apply_retract_advance(mode, state, &delivery, advance);
        }
    }
}

fn apply_owned_active_sync(
    mode: ApplyMode,
    state: &mut BoardWatchState,
    projection: &BoardProjection,
    thread_uid: EventId,
    items: &[OwnedActiveSync],
) {
    for item in items {
        if !item.retract_frontier.is_empty() {
            let role = if item.is_root {
                MessageRole::Root
            } else {
                MessageRole::Reply
            };
            apply_retract_event(
                mode,
                state,
                projection,
                RetractTarget {
                    thread_uid,
                    msg_uid: item.msg_uid,
                    role,
                    retract_frontier: &item.retract_frontier,
                    target: TargetRetractState::Active,
                },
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

fn apply_retract_advance(
    mode: ApplyMode,
    state: &mut BoardWatchState,
    delivery: &DeliveryCtx<'_>,
    advance: &WatchAdvance,
) {
    match advance {
        WatchAdvance::Retract {
            thread_uid,
            msg_uid,
            is_root,
            retract_frontier,
        } => {
            let role = if *is_root {
                MessageRole::Root
            } else {
                MessageRole::Reply
            };
            apply_retract_event(
                mode,
                state,
                delivery.projection,
                RetractTarget {
                    thread_uid: *thread_uid,
                    msg_uid: *msg_uid,
                    role,
                    retract_frontier,
                    target: TargetRetractState::Retracted,
                },
            );
        }
        WatchAdvance::Restore {
            thread_uid,
            msg_uid,
            is_root,
            ancestry_digest,
            retract_frontier,
        } => {
            delivery.apply(&mut state.cursor, *thread_uid, *msg_uid, *ancestry_digest);
            let role = if *is_root {
                MessageRole::Root
            } else {
                MessageRole::Reply
            };
            apply_retract_event(
                mode,
                state,
                delivery.projection,
                RetractTarget {
                    thread_uid: *thread_uid,
                    msg_uid: *msg_uid,
                    role,
                    retract_frontier,
                    target: TargetRetractState::Active,
                },
            );
        }
        _ => {}
    }
}

fn apply_message_advance(
    mode: ApplyMode,
    state: &mut BoardWatchState,
    delivery: &DeliveryCtx<'_>,
    msg: MessageAdvance<'_>,
) {
    delivery.apply(
        &mut state.cursor,
        msg.thread_uid,
        msg.msg_uid,
        msg.ancestry_digest,
    );
    let ancestry = delivery.projection.ancestry();
    update_or_insert_thread(state, msg.thread_uid, msg.initial_thread_state, |tc| {
        let existing = tc
            .message_retract_frontiers
            .get(&msg.msg_uid)
            .map_or(&[][..], Vec::as_slice);
        let allow = if mode == ApplyMode::InMemory || !tc.retracted_messages.contains(&msg.msg_uid)
        {
            true
        } else {
            should_advance_frontier(ancestry, existing, msg.retract_frontier)
        };
        if allow {
            tc.retracted_messages.remove(&msg.msg_uid);
            tc.known_active_messages.insert(msg.msg_uid);
            if msg.msg_uid == msg.thread_uid {
                tc.root_retracted = false;
            }
            if !msg.retract_frontier.is_empty()
                && (mode == ApplyMode::InMemory
                    || should_advance_frontier(ancestry, existing, msg.retract_frontier))
            {
                tc.message_retract_frontiers
                    .insert(msg.msg_uid, msg.retract_frontier.to_vec());
            }
        }
    });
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

fn apply_retract_event(
    mode: ApplyMode,
    state: &mut BoardWatchState,
    projection: &BoardProjection,
    change: RetractTarget<'_>,
) {
    let Some(tc) = state.watched_threads.get_mut(&change.thread_uid) else {
        return;
    };
    if mode == ApplyMode::OnDiskMonotonic {
        let existing = tc
            .message_retract_frontiers
            .get(&change.msg_uid)
            .map_or(&[][..], Vec::as_slice);
        if !should_advance_frontier(projection.ancestry(), existing, change.retract_frontier) {
            return;
        }
    }
    if change.retract_frontier.is_empty() {
        tc.message_retract_frontiers.remove(&change.msg_uid);
    } else {
        tc.message_retract_frontiers
            .insert(change.msg_uid, change.retract_frontier.to_vec());
    }
    match change.target {
        TargetRetractState::Retracted => {
            tc.known_active_messages.remove(&change.msg_uid);
            tc.retracted_messages.insert(change.msg_uid);
            if change.role == MessageRole::Root {
                tc.root_retracted = true;
            }
        }
        TargetRetractState::Active => {
            tc.retracted_messages.remove(&change.msg_uid);
            tc.known_active_messages.insert(change.msg_uid);
            if change.role == MessageRole::Root {
                tc.root_retracted = false;
            }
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
