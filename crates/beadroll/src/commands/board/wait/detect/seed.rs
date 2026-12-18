use std::collections::{BTreeMap, BTreeSet};

use beadroll_core::board::{
    BoardAncestry, BoardCaller, BoardCursor, BoardMessage, BoardProjection, BoardThread,
    DEFAULT_THREAD_KIND, HeadRef, ThreadCursor, ThreadStatus, ValidatedCoverage,
};
use beadroll_core::id::EventId;
use beadroll_store::{BoardStore, load_board_cursor_readonly};

use super::super::cursor_codec::{
    AwaitStateSnapshot, BoardKey, BoardWatchState, WaitFilter, WatchedThreadState,
};
use super::{is_event_unseen, thread_matches_filter};
use crate::commands::Failure;

pub(super) fn snapshot_awaiting(
    projection: &BoardProjection,
    thread: &BoardThread,
    caller: &BoardCaller,
) -> AwaitStateSnapshot {
    if projection.root_retracted(thread.uid) {
        return AwaitStateSnapshot::default();
    }
    let actionable_handles = thread.awaiting.actionable_handles();
    let summary = thread.awaiting.actionable_for(caller.handle());
    let mut caller_tag_ids: Vec<EventId> = summary.tags.iter().map(|t| t.event_id).collect();
    caller_tag_ids.sort_unstable();
    caller_tag_ids.dedup();
    let caller_requesters: Vec<String> = summary
        .tags
        .iter()
        .map(|t| t.by.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    AwaitStateSnapshot {
        actionable_handles,
        caller_actionable: summary.is_actionable(),
        caller_handoffs: summary.answer_kind,
        caller_tag_ids,
        caller_requesters,
    }
}

pub(super) fn snapshot_thread_state(
    projection: &BoardProjection,
    thread: &BoardThread,
    caller: &BoardCaller,
) -> WatchedThreadState {
    let mut known_active_messages = BTreeSet::new();
    let mut retracted_messages = BTreeSet::new();
    for &msg_uid in &thread.message_order {
        if let Some(msg) = projection.message(msg_uid) {
            if msg.is_retracted() {
                retracted_messages.insert(msg_uid);
            } else {
                known_active_messages.insert(msg_uid);
            }
        }
    }
    WatchedThreadState {
        status: thread.status(),
        status_winner_id: thread.status_winner().map(|(id, _)| id),
        kind: thread.kind().to_owned(),
        kind_winner_id: thread.kind_winner().map(|(id, _)| id),
        root_retracted: projection.root_retracted(thread.uid),
        known_active_messages,
        retracted_messages,
        awaiting: snapshot_awaiting(projection, thread, caller),
    }
}

pub(in super::super) fn seed_board_watch_state(
    key: BoardKey,
    filter: &WaitFilter,
    after_anchor: Option<EventId>,
    store: &BoardStore,
    projection: &BoardProjection,
    caller: &BoardCaller,
    now_ms: u64,
) -> Result<BoardWatchState, Failure> {
    let ancestry = projection.ancestry();
    let mut watched_threads = BTreeMap::new();

    if let Some(anchor_uid) = after_anchor {
        let mut cursor = BoardCursor::empty(caller, now_ms);
        if let WaitFilter::Thread { thread_uid, .. } = filter {
            if let Some(head) = HeadRef::from_ancestry(ancestry, anchor_uid) {
                cursor.threads.insert(
                    *thread_uid,
                    ThreadCursor {
                        heads: vec![head],
                        ..ThreadCursor::default()
                    },
                );
            }
            if let Some(thread) = projection.thread(*thread_uid) {
                watched_threads.insert(
                    *thread_uid,
                    seed_after_thread_state(projection, thread, caller, anchor_uid),
                );
            }
        }
        return Ok(BoardWatchState {
            key,
            caller_key: caller.key().to_owned(),
            cursor,
            watched_threads,
        });
    }

    if *filter == WaitFilter::Inbox {
        let cursor = load_board_cursor_readonly(store, projection, caller, now_ms)?;
        let coverage = ValidatedCoverage::validate_with_projection(&cursor, projection);
        for (&thread_uid, thread) in projection.threads() {
            let mut state = snapshot_thread_state(projection, thread, caller);
            state.known_active_messages.retain(|&msg_uid| {
                projection.message(msg_uid).is_some_and(|msg| {
                    caller.owns(&msg.actor)
                        || !is_event_unseen(&cursor, &coverage, ancestry, thread_uid, msg_uid)
                })
            });
            watched_threads.insert(thread_uid, state);
        }
        return Ok(BoardWatchState {
            key,
            caller_key: caller.key().to_owned(),
            cursor,
            watched_threads,
        });
    }

    let mut cursor = BoardCursor::empty(caller, now_ms);
    for (&thread_uid, thread) in projection.threads() {
        if !thread_matches_filter(filter, &key, thread) {
            continue;
        }
        let heads = maximal_thread_heads(ancestry, thread);
        if !heads.is_empty() {
            cursor.threads.insert(
                thread_uid,
                ThreadCursor {
                    heads,
                    ..ThreadCursor::default()
                },
            );
        }
        watched_threads.insert(
            thread_uid,
            snapshot_thread_state(projection, thread, caller),
        );
    }
    Ok(BoardWatchState {
        key,
        caller_key: caller.key().to_owned(),
        cursor,
        watched_threads,
    })
}

fn seed_after_thread_state(
    projection: &BoardProjection,
    thread: &BoardThread,
    caller: &BoardCaller,
    anchor_uid: EventId,
) -> WatchedThreadState {
    let ancestry = projection.ancestry();
    let mut known_active_messages = BTreeSet::new();
    let mut retracted_messages = BTreeSet::new();
    for &msg_uid in &thread.message_order {
        if !ancestry.reaches_or_eq(anchor_uid, msg_uid) {
            continue;
        }
        if let Some(msg) = projection.message(msg_uid) {
            if msg.is_retracted() {
                retracted_messages.insert(msg_uid);
            } else {
                known_active_messages.insert(msg_uid);
            }
        }
    }
    let root_retracted = projection.root_retracted(thread.uid)
        && projection
            .message(thread.uid)
            .and_then(BoardMessage::retract_winner)
            .is_some_and(|(id, _)| ancestry.reaches_or_eq(anchor_uid, id));
    let (status, status_winner_id) = match thread.status_winner() {
        Some((id, head)) if ancestry.reaches_or_eq(anchor_uid, id) => (head.status, Some(id)),
        _ => (ThreadStatus::Open, Some(thread.uid)),
    };
    let (kind, kind_winner_id) = match thread.kind_winner() {
        Some((id, head)) if ancestry.reaches_or_eq(anchor_uid, id) => (head.kind.clone(), Some(id)),
        _ => (DEFAULT_THREAD_KIND.to_owned(), Some(thread.uid)),
    };
    WatchedThreadState {
        status,
        status_winner_id,
        kind,
        kind_winner_id,
        root_retracted,
        known_active_messages,
        retracted_messages,
        awaiting: snapshot_awaiting(projection, thread, caller),
    }
}

fn maximal_thread_heads(ancestry: &BoardAncestry, thread: &BoardThread) -> Vec<HeadRef> {
    let mut ids: Vec<EventId> = thread
        .message_order
        .iter()
        .copied()
        .chain(thread.status_heads.iter().map(|(&id, _)| id))
        .chain(thread.kind_heads.iter().map(|(&id, _)| id))
        .chain(thread.await_ops.iter().map(|op| op.event_id))
        .filter(|id| ancestry.contains(*id))
        .collect();
    ids.sort_unstable();
    ids.dedup();
    let maximal: Vec<EventId> = ids
        .iter()
        .copied()
        .filter(|&id| !ids.iter().any(|&other| ancestry.reaches(other, id)))
        .collect();
    let mut refs: Vec<HeadRef> = maximal
        .into_iter()
        .filter_map(|id| HeadRef::from_ancestry(ancestry, id))
        .collect();
    refs.sort_unstable_by_key(|h| h.id);
    refs
}
