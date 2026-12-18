use beadroll_core::board::{
    BoardAncestry, BoardCaller, BoardCursor, BoardInboxDelta, BoardProjection, Digest128,
    ThreadDeliveryDelta,
};
use beadroll_core::id::EventId;
use beadroll_core::state::IdMap;

use super::super::cursor_codec::{AwaitStateSnapshot, BoardWatchState, WatchedThreadState};
use super::{OwnedActiveSync, SilentOpDelivery, WatchAdvance};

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

struct RetractTarget {
    thread_uid: EventId,
    msg_uid: EventId,
    role: MessageRole,
    op_uid: Option<EventId>,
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

pub(in super::super) fn apply_silent_op_delivery(
    state: &mut BoardWatchState,
    projection: &BoardProjection,
    caller: &BoardCaller,
    now_ms: u64,
    item: &SilentOpDelivery,
) {
    let delivery = DeliveryCtx {
        projection,
        caller,
        now_ms,
    };
    delivery.apply(
        &mut state.cursor,
        item.thread_uid,
        item.op_id,
        item.ancestry_digest,
    );
    if let Some(tc) = state.watched_threads.get_mut(&item.thread_uid) {
        tc.delivered_escalate_ops.remove(&item.op_id);
    }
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
            initial_thread_state,
        } => apply_message_advance(
            mode,
            state,
            &delivery,
            *thread_uid,
            *msg_uid,
            *ancestry_digest,
            initial_thread_state.as_ref(),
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
                    || should_advance_awaiting(ancestry, &tc.awaiting, awaiting)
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
            initial_thread_state,
        } => {
            delivery.apply_opt(&mut state.cursor, *thread_uid, *op_delivery);
            let fresh_heads = projection.thread(*thread_uid).map(|t| &t.kind_heads);
            update_or_insert_thread(state, *thread_uid, initial_thread_state.as_ref(), |tc| {
                if let Some(op_id) = compound_escalate_op {
                    tc.delivered_escalate_ops.insert(*op_id);
                }
                if mode == ApplyMode::InMemory
                    || should_advance_register_on_disk(
                        ancestry,
                        fresh_heads,
                        tc.kind_winner_id,
                        *kind_winner_id,
                    )
                {
                    tc.kind = kind.clone();
                    tc.kind_winner_id = *kind_winner_id;
                }
            });
        }
        WatchAdvance::Status {
            thread_uid,
            status,
            status_winner_id,
            initial_thread_state,
        } => {
            let fresh_heads = projection.thread(*thread_uid).map(|t| &t.status_heads);
            update_or_insert_thread(state, *thread_uid, initial_thread_state.as_ref(), |tc| {
                if mode == ApplyMode::InMemory
                    || should_advance_register_on_disk(
                        ancestry,
                        fresh_heads,
                        tc.status_winner_id,
                        *status_winner_id,
                    )
                {
                    tc.status = *status;
                    tc.status_winner_id = *status_winner_id;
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
        if let Some(op_id) = item.retract_op {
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
                    op_uid: Some(op_id),
                    target: TargetRetractState::Active,
                },
            );
        } else if let Some(tc) = state.watched_threads.get_mut(&thread_uid) {
            let skip = mode == ApplyMode::OnDiskMonotonic
                && (tc.retracted_messages.contains(&item.msg_uid)
                    || tc.message_retract_winners.contains_key(&item.msg_uid));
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
            op_uid,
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
                    op_uid: *op_uid,
                    target: TargetRetractState::Retracted,
                },
            );
        }
        WatchAdvance::Restore {
            thread_uid,
            msg_uid,
            is_root,
            ancestry_digest,
            op_uid,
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
                    op_uid: *op_uid,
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
    thread_uid: EventId,
    msg_uid: EventId,
    ancestry_digest: Digest128,
    initial_thread_state: Option<&WatchedThreadState>,
) {
    delivery.apply(&mut state.cursor, thread_uid, msg_uid, ancestry_digest);
    update_or_insert_thread(state, thread_uid, initial_thread_state, |tc| {
        let skip = mode == ApplyMode::OnDiskMonotonic
            && (tc.retracted_messages.contains(&msg_uid)
                || tc.message_retract_winners.contains_key(&msg_uid));
        if !skip {
            tc.retracted_messages.remove(&msg_uid);
            tc.known_active_messages.insert(msg_uid);
        }
    });
}

fn should_advance_register_on_disk<H>(
    ancestry: &BoardAncestry,
    fresh_heads: Option<&IdMap<H>>,
    existing: Option<EventId>,
    incoming: Option<EventId>,
) -> bool {
    match (existing, incoming) {
        (None, _) => true,
        (Some(old), None) => !ancestry.contains(old),
        (Some(old), Some(new)) => {
            if old == new || !ancestry.contains(old) {
                return true;
            }
            if ancestry.reaches(old, new) {
                return false;
            }
            if ancestry.reaches(new, old) {
                return true;
            }
            let Some(heads) = fresh_heads else {
                return new >= old;
            };
            match (heads.contains_key(&old), heads.contains_key(&new)) {
                (false, true) => true,
                (true, false) => false,
                _ => new >= old,
            }
        }
    }
}

fn should_advance_awaiting(
    ancestry: &BoardAncestry,
    existing: &AwaitStateSnapshot,
    incoming: &AwaitStateSnapshot,
) -> bool {
    if existing.await_frontier.is_empty()
        || existing
            .await_frontier
            .iter()
            .all(|&id| !ancestry.contains(id))
    {
        return true;
    }
    if incoming.await_frontier.is_empty() {
        return false;
    }
    if existing.await_frontier == incoming.await_frontier {
        return true;
    }
    let existing_dominates = incoming.await_frontier.iter().all(|&inc_id| {
        existing
            .await_frontier
            .iter()
            .any(|&ex_id| ancestry.reaches_or_eq(ex_id, inc_id))
    });
    !existing_dominates
}

fn apply_retract_event(
    mode: ApplyMode,
    state: &mut BoardWatchState,
    projection: &BoardProjection,
    change: RetractTarget,
) {
    let Some(tc) = state.watched_threads.get_mut(&change.thread_uid) else {
        return;
    };
    if mode == ApplyMode::OnDiskMonotonic {
        let fresh_heads = projection
            .message(change.msg_uid)
            .map(|msg| &msg.retract_heads);
        let existing = tc.message_retract_winners.get(&change.msg_uid).copied();
        if !should_advance_register_on_disk(
            projection.ancestry(),
            fresh_heads,
            existing,
            change.op_uid,
        ) {
            return;
        }
    }
    if let Some(op_id) = change.op_uid {
        tc.message_retract_winners.insert(change.msg_uid, op_id);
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
