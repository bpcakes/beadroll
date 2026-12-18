use std::collections::{BTreeMap, BTreeSet};

use beadroll_core::board::{
    AwaitKindTag, BoardAncestry, BoardCaller, BoardCursor, BoardProjection, BoardThread,
    DEFAULT_THREAD_KIND, HeadRef, ThreadAwaiting, ThreadContext, ThreadCursor, ValidatedCoverage,
    classify_standalone_await_tag, is_unseen_event, maximal_ids, recompute_awaiting,
};
use beadroll_core::id::EventId;
use beadroll_core::state::IdMap;
use beadroll_store::{BoardStore, load_board_cursor_readonly};

use super::super::cursor_codec::{
    AwaitStateSnapshot, BoardKey, BoardWatchState, WaitFilter, WatchedThreadState,
};
use super::thread_matches_filter;
use crate::commands::Failure;

#[derive(Clone, Copy, PartialEq, Eq)]
enum RootVisibility {
    Visible,
    Retracted,
}

pub(in super::super) struct SeedBoardInput<'a> {
    pub(in super::super) key: BoardKey,
    pub(in super::super) filter: &'a WaitFilter,
    pub(in super::super) after_anchor: Option<EventId>,
    pub(in super::super) anchor_projection: Option<&'a BoardProjection>,
    pub(in super::super) store: &'a BoardStore,
    pub(in super::super) projection: &'a BoardProjection,
    pub(in super::super) caller: &'a BoardCaller,
    pub(in super::super) current_project: Option<&'a str>,
    pub(in super::super) now_ms: u64,
}

fn compute_await_frontier(projection: &BoardProjection, thread: &BoardThread) -> Vec<EventId> {
    let ancestry = projection.ancestry();
    let retract_ids = thread.message_order.iter().flat_map(|&msg_uid| {
        projection
            .message(msg_uid)
            .into_iter()
            .flat_map(|msg| msg.retract_heads.iter().map(|(&id, _)| id))
    });
    let ids = thread
        .await_ops
        .iter()
        .map(|op| op.event_id)
        .chain(retract_ids);
    maximal_ids(ancestry, ids)
}

fn snapshot_awaiting_from(
    awaiting: &ThreadAwaiting,
    caller: &BoardCaller,
    root: RootVisibility,
    await_frontier: Vec<EventId>,
) -> AwaitStateSnapshot {
    if root == RootVisibility::Retracted {
        return AwaitStateSnapshot {
            await_frontier,
            ..AwaitStateSnapshot::default()
        };
    }
    let actionable_handles = awaiting.actionable_handles();
    let summary = awaiting.actionable_for(caller.handle());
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
        await_frontier,
    }
}

pub(super) fn snapshot_awaiting(
    projection: &BoardProjection,
    thread: &BoardThread,
    caller: &BoardCaller,
) -> AwaitStateSnapshot {
    let frontier = compute_await_frontier(projection, thread);
    let root = if projection.root_retracted(thread.uid) {
        RootVisibility::Retracted
    } else {
        RootVisibility::Visible
    };
    snapshot_awaiting_from(&thread.awaiting, caller, root, frontier)
}

pub(super) fn id_map_keys<V>(map: &IdMap<V>) -> Vec<EventId> {
    map.iter().map(|(&id, _)| id).collect()
}

pub(super) fn snapshot_thread_state(
    projection: &BoardProjection,
    thread: &BoardThread,
    caller: &BoardCaller,
) -> WatchedThreadState {
    let mut known_active_messages = BTreeSet::new();
    let mut retracted_messages = BTreeSet::new();
    let mut message_retract_frontiers = BTreeMap::new();
    for &msg_uid in &thread.message_order {
        if let Some(msg) = projection.message(msg_uid) {
            if !msg.retract_heads.is_empty() {
                message_retract_frontiers.insert(msg_uid, id_map_keys(&msg.retract_heads));
            }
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
        status_frontier: id_map_keys(&thread.status_heads),
        kind: thread.kind().to_owned(),
        kind_winner_id: thread.kind_winner().map(|(id, _)| id),
        kind_frontier: id_map_keys(&thread.kind_heads),
        root_retracted: projection.root_retracted(thread.uid),
        known_active_messages,
        retracted_messages,
        message_retract_frontiers,
        delivered_escalate_ops: BTreeSet::new(),
        awaiting: snapshot_awaiting(projection, thread, caller),
    }
}

pub(in super::super) fn seed_board_watch_state(
    input: SeedBoardInput<'_>,
) -> Result<BoardWatchState, Failure> {
    let ancestry = input.projection.ancestry();
    let mut watched_threads = BTreeMap::new();

    if let Some(anchor_uid) = input.after_anchor {
        let mut cursor = BoardCursor::empty(input.caller, input.now_ms);
        if let WaitFilter::Thread { thread_uid, .. } = input.filter {
            if let Some(head) = HeadRef::from_ancestry(ancestry, anchor_uid) {
                cursor.threads.insert(
                    *thread_uid,
                    ThreadCursor {
                        heads: vec![head],
                        ..ThreadCursor::default()
                    },
                );
            }
            if let Some(anchor_proj) = input.anchor_projection
                && let Some(anchor_thread) = anchor_proj.thread(*thread_uid)
            {
                watched_threads.insert(
                    *thread_uid,
                    snapshot_thread_state(anchor_proj, anchor_thread, input.caller),
                );
            }
        }
        return Ok(BoardWatchState {
            key: input.key,
            caller_key: input.caller.key().to_owned(),
            cursor,
            watched_threads,
        });
    }

    if *input.filter == WaitFilter::Inbox {
        let cursor =
            load_board_cursor_readonly(input.store, input.projection, input.caller, input.now_ms)?;
        let coverage = ValidatedCoverage::validate_with_projection(&cursor, input.projection);
        for (&thread_uid, thread) in input.projection.threads() {
            let state = seed_inbox_thread_state(
                input.projection,
                thread,
                input.caller,
                input.current_project,
                &cursor,
                &coverage,
            );
            watched_threads.insert(thread_uid, state);
        }
        return Ok(BoardWatchState {
            key: input.key,
            caller_key: input.caller.key().to_owned(),
            cursor,
            watched_threads,
        });
    }

    let mut cursor = BoardCursor::empty(input.caller, input.now_ms);
    for (&thread_uid, thread) in input.projection.threads() {
        if !thread_matches_filter(input.filter, &input.key, thread) {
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
            snapshot_thread_state(input.projection, thread, input.caller),
        );
    }
    Ok(BoardWatchState {
        key: input.key,
        caller_key: input.caller.key().to_owned(),
        cursor,
        watched_threads,
    })
}

fn seed_inbox_thread_state(
    projection: &BoardProjection,
    thread: &BoardThread,
    caller: &BoardCaller,
    current_project: Option<&str>,
    cursor: &BoardCursor,
    coverage: &ValidatedCoverage,
) -> WatchedThreadState {
    let ancestry = projection.ancestry();
    let mut state = snapshot_thread_state(projection, thread, caller);
    state.known_active_messages.retain(|&msg_uid| {
        projection.message(msg_uid).is_some_and(|msg| {
            caller.owns(&msg.actor)
                || !is_unseen_event(cursor, coverage, ancestry, thread.uid, msg_uid)
        })
    });
    state.message_retract_frontiers.retain(|id, _| {
        state.known_active_messages.contains(id) || state.retracted_messages.contains(id)
    });

    if state.root_retracted {
        return state;
    }

    let ctx = ThreadContext::for_thread(projection, thread, caller, current_project);
    let mut has_unseen_escalate = false;
    let mut has_unseen_await = false;
    for op in &thread.await_ops {
        if !is_unseen_event(cursor, coverage, ancestry, thread.uid, op.event_id) {
            continue;
        }
        if let Some((tag, _)) = classify_standalone_await_tag(thread, op, caller, ctx) {
            match tag {
                AwaitKindTag::Escalated => has_unseen_escalate = true,
                AwaitKindTag::AwaitAdded => has_unseen_await = true,
                AwaitKindTag::AwaitAndEscalate => {
                    has_unseen_escalate = true;
                    has_unseen_await = true;
                }
            }
        }
    }

    if has_unseen_escalate
        && state
            .kind_winner_id
            .is_some_and(|id| is_unseen_event(cursor, coverage, ancestry, thread.uid, id))
    {
        let seen_kinds: Vec<(EventId, &str)> = thread
            .kind_heads
            .iter()
            .filter(|&(&id, _)| !is_unseen_event(cursor, coverage, ancestry, thread.uid, id))
            .map(|(&id, head)| (id, head.kind.as_str()))
            .collect();
        state.kind_frontier = seen_kinds.iter().map(|&(id, _)| id).collect();
        match seen_kinds.last() {
            Some(&(id, kind)) => {
                state.kind = kind.to_owned();
                state.kind_winner_id = Some(id);
            }
            None => {
                state.kind = DEFAULT_THREAD_KIND.to_owned();
                state.kind_winner_id = None;
            }
        }
    }

    if has_unseen_await {
        let seen_ops: Vec<_> = thread
            .await_ops
            .iter()
            .filter(|op| !is_unseen_event(cursor, coverage, ancestry, thread.uid, op.event_id))
            .cloned()
            .collect();
        let seen_awaiting = recompute_awaiting(&seen_ops, &state.retracted_messages, ancestry);
        let seen_frontier = maximal_ids(ancestry, seen_ops.iter().map(|op| op.event_id));
        state.awaiting = snapshot_awaiting_from(
            &seen_awaiting,
            caller,
            RootVisibility::Visible,
            seen_frontier,
        );
    }

    state
}

fn maximal_thread_heads(ancestry: &BoardAncestry, thread: &BoardThread) -> Vec<HeadRef> {
    let ids = thread
        .message_order
        .iter()
        .copied()
        .chain(thread.status_heads.iter().map(|(&id, _)| id))
        .chain(thread.kind_heads.iter().map(|(&id, _)| id))
        .chain(thread.await_ops.iter().map(|op| op.event_id));
    let mut refs: Vec<HeadRef> = maximal_ids(ancestry, ids)
        .into_iter()
        .filter_map(|id| HeadRef::from_ancestry(ancestry, id))
        .collect();
    refs.sort_unstable_by_key(|h| h.id);
    refs
}
