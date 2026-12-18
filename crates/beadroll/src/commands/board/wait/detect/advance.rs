use beadroll_core::board::{
    BoardCaller, BoardCursor, BoardInboxDelta, BoardProjection, Digest128, ThreadDeliveryDelta,
};
use beadroll_core::id::EventId;

use super::super::cursor_codec::{BoardWatchState, WatchedThreadState};
use super::WatchAdvance;

pub(in super::super) fn apply_watch_advance(
    state: &mut BoardWatchState,
    projection: &BoardProjection,
    caller: &BoardCaller,
    advance: &WatchAdvance,
    now_ms: u64,
) {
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
        } => {
            delivery.apply(&mut state.cursor, *thread_uid, *msg_uid, *ancestry_digest);
            update_or_insert_thread(state, *thread_uid, initial_thread_state.as_ref(), |tc| {
                tc.retracted_messages.remove(msg_uid);
                tc.known_active_messages.insert(*msg_uid);
            });
        }
        WatchAdvance::Await {
            thread_uid,
            op_delivery,
            awaiting,
            initial_thread_state,
        } => {
            delivery.apply_opt(&mut state.cursor, *thread_uid, *op_delivery);
            update_or_insert_thread(state, *thread_uid, initial_thread_state.as_ref(), |tc| {
                tc.awaiting = awaiting.clone();
            });
        }
        WatchAdvance::Escalate {
            thread_uid,
            op_delivery,
            kind,
            kind_winner_id,
            initial_thread_state,
        } => {
            delivery.apply_opt(&mut state.cursor, *thread_uid, *op_delivery);
            update_or_insert_thread(state, *thread_uid, initial_thread_state.as_ref(), |tc| {
                tc.kind = kind.clone();
                tc.kind_winner_id = *kind_winner_id;
            });
        }
        WatchAdvance::Status {
            thread_uid,
            status,
            status_winner_id,
            initial_thread_state,
        } => {
            update_or_insert_thread(state, *thread_uid, initial_thread_state.as_ref(), |tc| {
                tc.status = *status;
                tc.status_winner_id = *status_winner_id;
            });
        }
        WatchAdvance::Retract {
            thread_uid,
            msg_uid,
            is_root,
        } => {
            let role = if *is_root {
                MessageRole::Root
            } else {
                MessageRole::Reply
            };
            apply_retract(state, *thread_uid, *msg_uid, role);
        }
        WatchAdvance::Restore {
            thread_uid,
            msg_uid,
            is_root,
            ancestry_digest,
        } => {
            delivery.apply(&mut state.cursor, *thread_uid, *msg_uid, *ancestry_digest);
            let role = if *is_root {
                MessageRole::Root
            } else {
                MessageRole::Reply
            };
            apply_restore(state, *thread_uid, *msg_uid, role);
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MessageRole {
    Root,
    Reply,
}

fn apply_retract(
    state: &mut BoardWatchState,
    thread_uid: EventId,
    msg_uid: EventId,
    role: MessageRole,
) {
    if let Some(tc) = state.watched_threads.get_mut(&thread_uid) {
        tc.known_active_messages.remove(&msg_uid);
        tc.retracted_messages.insert(msg_uid);
        if role == MessageRole::Root {
            tc.root_retracted = true;
        }
    }
}

fn apply_restore(
    state: &mut BoardWatchState,
    thread_uid: EventId,
    msg_uid: EventId,
    role: MessageRole,
) {
    if let Some(tc) = state.watched_threads.get_mut(&thread_uid) {
        tc.retracted_messages.remove(&msg_uid);
        tc.known_active_messages.insert(msg_uid);
        if role == MessageRole::Root {
            tc.root_retracted = false;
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
