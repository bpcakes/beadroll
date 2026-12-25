use std::collections::{BTreeMap, BTreeSet};

use crate::board::{
    AwaitKindTag, AwaitOpKind, BoardCaller, BoardCursor, BoardMessage, BoardProjection,
    BoardThread, HeadRef, InboxScope, ThreadAwaiting, ThreadContext, ThreadCursor,
    ValidatedCoverage, classify_standalone_await_tag, is_unseen_event, maximal_ids,
    recompute_awaiting, thread_is_mine,
};
use crate::id::EventId;
use crate::state::IdMap;

use super::super::cursor_codec::{
    AwaitStateSnapshot, BoardKey, BoardWatchState, WaitFilter, WatchedThreadState,
};
use super::thread_matches_filter;

#[derive(Clone, Copy, PartialEq, Eq)]
enum RootVisibility {
    Visible,
    Retracted,
}

pub struct SeedBoardInput<'a> {
    pub key: BoardKey,
    pub projection: &'a BoardProjection,
    pub caller: &'a BoardCaller,
    pub current_project: Option<&'a str>,
    pub now_ms: u64,
}

pub enum WatchBaseline<'a> {
    Inbox(BoardCursor),
    InboxScoped(BoardCursor, InboxScope),
    Current(&'a WaitFilter),
    After {
        thread_uid: EventId,
        anchor_uid: EventId,
        projection: &'a BoardProjection,
    },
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
        delivered_escalate_ops: BTreeMap::new(),
        awaiting: snapshot_awaiting(projection, thread, caller),
    }
}

pub fn seed_board_watch_state(
    input: SeedBoardInput<'_>,
    baseline: WatchBaseline<'_>,
) -> BoardWatchState {
    let ancestry = input.projection.ancestry();
    let mut watched_threads = BTreeMap::new();
    let cursor = match baseline {
        WatchBaseline::After {
            thread_uid,
            anchor_uid,
            projection,
        } => {
            let mut cursor = BoardCursor::empty(input.caller, input.now_ms);
            if let Some(head) = HeadRef::from_ancestry(ancestry, anchor_uid) {
                cursor.threads.insert(
                    thread_uid,
                    ThreadCursor {
                        heads: vec![head],
                        ..ThreadCursor::default()
                    },
                );
            }
            if let Some(thread) = projection.thread(thread_uid) {
                watched_threads.insert(
                    thread_uid,
                    snapshot_thread_state(projection, thread, input.caller),
                );
            }
            cursor
        }
        WatchBaseline::Inbox(cursor) => {
            seed_inbox_baseline(&input, cursor, InboxScope::All, &mut watched_threads)
        }
        WatchBaseline::InboxScoped(cursor, scope) => {
            seed_inbox_baseline(&input, cursor, scope, &mut watched_threads)
        }
        WatchBaseline::Current(filter) => {
            let mut cursor = BoardCursor::empty(input.caller, input.now_ms);
            for (&thread_uid, thread) in input.projection.threads() {
                if !thread_matches_filter(filter, &input.key, thread) {
                    continue;
                }
                if *filter == WaitFilter::InboxMine
                    && !thread_is_mine(input.projection, thread, input.caller)
                {
                    continue;
                }
                let mut thread_cursor = ThreadCursor::at_frontier(ancestry, thread);
                let mut state = snapshot_thread_state(input.projection, thread, input.caller);
                if *filter == WaitFilter::InboxMine {
                    for &msg_uid in &thread.message_order {
                        if let Some(msg) = input.projection.message(msg_uid)
                            && msg.is_retracted()
                            && !input.caller.owns(&msg.actor)
                        {
                            thread_cursor.deferred_retracted.insert(msg_uid);
                            state.retracted_messages.remove(&msg_uid);
                        }
                    }
                    state.message_retract_frontiers.retain(|id, _| {
                        state.known_active_messages.contains(id)
                            || state.retracted_messages.contains(id)
                    });
                }
                if !thread_cursor.is_empty() {
                    cursor.threads.insert(thread_uid, thread_cursor);
                }
                watched_threads.insert(thread_uid, state);
            }
            cursor
        }
    };
    BoardWatchState {
        key: input.key,
        caller_key: input.caller.key().to_owned(),
        cursor,
        watched_threads,
    }
}

#[derive(Clone, Copy)]
pub(super) enum SeedVisibility<'a> {
    Full,
    Inbox(&'a BoardCaller),
    PersonalInbox(&'a BoardCaller),
}

pub(super) fn cursor_delivered_or_owned(
    thread_uid: EventId,
    msg: &BoardMessage,
    cursor: &BoardCursor,
    coverage: &ValidatedCoverage<'_>,
    caller: &BoardCaller,
) -> bool {
    if caller.owns(&msg.actor) {
        return true;
    }
    if is_unseen_event(cursor, coverage, thread_uid, msg.uid) {
        return false;
    }
    if msg.is_retracted()
        && cursor
            .threads
            .get(&thread_uid)
            .is_some_and(|tc| tc.retracted_overflow_digest.is_some())
    {
        return false;
    }
    coverage.covers_by_thread_only(thread_uid, msg.uid)
}

impl WatchedThreadState {
    pub(super) fn retain_visible_messages(
        &mut self,
        projection: &BoardProjection,
        thread_uid: EventId,
        cursor: &BoardCursor,
        coverage: &ValidatedCoverage<'_>,
        visibility: SeedVisibility<'_>,
    ) {
        match visibility {
            SeedVisibility::Full => {
                self.known_active_messages.retain(|&id| {
                    projection.message(id).is_some()
                        && !is_unseen_event(cursor, coverage, thread_uid, id)
                });
            }
            SeedVisibility::Inbox(caller) => {
                self.known_active_messages.retain(|&id| {
                    projection.message(id).is_some_and(|msg| {
                        caller.owns(&msg.actor)
                            || !is_unseen_event(cursor, coverage, thread_uid, id)
                    })
                });
            }
            SeedVisibility::PersonalInbox(caller) => {
                let keep = |&id: &EventId| {
                    projection.message(id).is_some_and(|msg| {
                        cursor_delivered_or_owned(thread_uid, msg, cursor, coverage, caller)
                    })
                };
                self.known_active_messages.retain(keep);
                self.retracted_messages.retain(keep);
            }
        }
        self.message_retract_frontiers.retain(|id, _| {
            self.known_active_messages.contains(id) || self.retracted_messages.contains(id)
        });
    }
}

// Current heads omit superseded kinds. The caller also knows their own changes,
// which never produce a standalone escalation in their inbox.
pub(super) fn seen_kind_frontier(
    projection: &BoardProjection,
    thread: &BoardThread,
    caller: &BoardCaller,
    observed: impl Fn(EventId) -> bool,
) -> Vec<EventId> {
    let seen = thread.await_ops.iter().filter(|op| {
        matches!(op.kind, AwaitOpKind::ThreadAwait { kind: Some(_), .. })
            && (caller.owns(&op.actor) || observed(op.event_id))
    });
    maximal_ids(
        projection.ancestry(),
        std::iter::once(thread.uid).chain(seen.map(|op| op.event_id)),
    )
}

fn thread_has_retracted_personal_history(
    projection: &BoardProjection,
    thread: &BoardThread,
    cursor: &BoardCursor,
    coverage: &ValidatedCoverage<'_>,
    caller: &BoardCaller,
) -> bool {
    let delivered_retracted = |msg: &BoardMessage| {
        msg.is_retracted() && cursor_delivered_or_owned(thread.uid, msg, cursor, coverage, caller)
    };
    let has_retracted_delivered = thread
        .message_order
        .iter()
        .any(|&uid| projection.message(uid).is_some_and(delivered_retracted));
    if !has_retracted_delivered {
        return false;
    }
    let handle = caller.handle();
    let message_involves_caller = thread.message_order.iter().any(|&uid| {
        let Some(msg) = projection.message(uid) else {
            return false;
        };
        if msg.is_retracted() && !delivered_retracted(msg) {
            return false;
        }
        if caller.owns(&msg.actor)
            || msg
                .mentions
                .iter()
                .any(|mention| mention == handle || mention == "all")
        {
            return true;
        }
        msg.reply_to.is_some_and(|parent_uid| {
            projection
                .message(parent_uid)
                .is_some_and(|parent| caller.owns(&parent.actor))
        })
    });
    if message_involves_caller {
        return true;
    }
    if thread
        .await_ops
        .iter()
        .any(|op| matches!(op.kind, AwaitOpKind::ThreadAwait { .. }) && caller.owns(&op.actor))
    {
        return true;
    }
    let mut excluded = thread.excluded_await_ops(projection.messages());
    excluded.retain(|&uid| !projection.message(uid).is_some_and(delivered_retracted));
    recompute_awaiting(&thread.await_ops, &excluded, projection.ancestry())
        .actionable_for(handle)
        .is_actionable()
}

fn seed_inbox_baseline(
    input: &SeedBoardInput<'_>,
    cursor: BoardCursor,
    scope: InboxScope,
    watched_threads: &mut BTreeMap<EventId, WatchedThreadState>,
) -> BoardCursor {
    let coverage = ValidatedCoverage::validate_with_projection(&cursor, input.projection);
    for (&thread_uid, thread) in input.projection.threads() {
        if scope == InboxScope::Mine
            && !thread_is_mine(input.projection, thread, input.caller)
            && !thread_has_retracted_personal_history(
                input.projection,
                thread,
                &cursor,
                &coverage,
                input.caller,
            )
        {
            continue;
        }
        let state = seed_inbox_thread_state(
            input.projection,
            thread,
            input.caller,
            input.current_project,
            scope,
            &cursor,
            &coverage,
        );
        watched_threads.insert(thread_uid, state);
    }
    cursor
}

fn seed_inbox_thread_state(
    projection: &BoardProjection,
    thread: &BoardThread,
    caller: &BoardCaller,
    current_project: Option<&str>,
    scope: InboxScope,
    cursor: &BoardCursor,
    coverage: &ValidatedCoverage<'_>,
) -> WatchedThreadState {
    let ancestry = projection.ancestry();
    let mut state = snapshot_thread_state(projection, thread, caller);
    let visibility = match scope {
        InboxScope::All => SeedVisibility::Inbox(caller),
        InboxScope::Mine => SeedVisibility::PersonalInbox(caller),
    };
    state.retain_visible_messages(projection, thread.uid, cursor, coverage, visibility);

    if state.root_retracted {
        return state;
    }

    let ctx = ThreadContext::for_thread(projection, thread, caller, current_project);
    let mut has_unseen_escalate = false;
    let mut has_unseen_await = false;
    for op in &thread.await_ops {
        if !is_unseen_event(cursor, coverage, thread.uid, op.event_id) {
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

    if has_unseen_escalate {
        state.kind_frontier = seen_kind_frontier(projection, thread, caller, |id| {
            !is_unseen_event(cursor, coverage, thread.uid, id)
        });
        state.kind_winner_id = state.kind_frontier.last().copied();
        if let Some(kind) = state.kind_winner_id.and_then(|id| thread.kind_change(id)) {
            state.kind = kind.to_owned();
        }
    }

    if has_unseen_await {
        let seen_ops: Vec<_> = thread
            .await_ops
            .iter()
            .filter(|op| !is_unseen_event(cursor, coverage, thread.uid, op.event_id))
            .cloned()
            .collect();
        let excluded = thread.excluded_await_ops(projection.messages());
        let seen_awaiting = recompute_awaiting(&seen_ops, &excluded, ancestry);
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
