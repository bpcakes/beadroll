use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use beadroll_core::board::{BoardCaller, BoardProjection, InboxPriority};
use beadroll_core::code::Code;
use beadroll_core::id::EventId;
use beadroll_git::Deadline;
use beadroll_store::Settings;

use super::cursor_codec::{BoardKey, BoardWatchState, WaitFilter, WatchedThreadState};
use super::cursor_file::{BoardAdvanceCommit, CursorFileHandle};
use super::detect::{
    CollectBoardInput, WatchAdvance, WatchEvent, apply_watch_advance, collect_board_events,
};
use super::poll::{
    BoardPollOutcome, PollContext, PollTracker, poll_one_board, sleep_poll_interval,
};
use crate::commands::board::{
    BoardScope, Freshness, PullMode, SelectedBoard, SkippedBoard, StreamMode,
};
use crate::commands::{ExitKind, Failure};

pub(super) struct TrackedBoard {
    pub(super) selected: SelectedBoard,
    pub(super) key: BoardKey,
    pub(super) prefix: String,
    pub(super) caller: BoardCaller,
    pub(super) handle: String,
    pub(super) project: Option<String>,
    pub(super) watch_state: BoardWatchState,
    pub(super) last_projection: Arc<BoardProjection>,
    pub(super) tracker: PollTracker,
    pub(super) freshness: Freshness,
}

pub(super) struct WatchSession {
    pub(super) detached: Arc<Settings>,
    pub(super) boards: Vec<TrackedBoard>,
    pub(super) scope: BoardScope,
    pub(super) filter: WaitFilter,
    pub(super) caller_binding: String,
    pub(super) cursor_handle: Option<CursorFileHandle>,
    pub(super) pull_mode: PullMode,
    pub(super) interval: Duration,
    pub(super) overall_deadline: Deadline,
    pub(super) stream_mode: StreamMode,
    pub(super) skipped: Vec<SkippedBoard>,
    pub(super) next_wake_hint: Option<Duration>,
}

pub(super) type SilentTrackMap = Vec<(BoardKey, Vec<(EventId, WatchedThreadState)>)>;
pub(super) type OwnedSyncMap = Vec<(BoardKey, Vec<(EventId, Vec<EventId>)>)>;

pub(super) fn wait_next_tick(session: &WatchSession) -> Result<(), Failure> {
    let sleep_for = session
        .next_wake_hint
        .map_or(session.interval, |hint| hint.min(session.interval));
    let wake = Deadline::after(sleep_for);
    let cancel = session.detached.git.cancellation().map(Arc::as_ref);
    sleep_poll_interval(wake, session.overall_deadline, cancel)
}

pub(super) fn poll_session_boards(
    session: &mut WatchSession,
    mut emit_warning: impl FnMut(Failure),
) -> Result<(), Failure> {
    let poll_ctx = PollContext {
        detached: &session.detached,
        pull_mode: session.pull_mode,
        scope: session.scope,
        interval: session.interval,
        overall_deadline: session.overall_deadline,
    };
    let mut min_wake_hint: Option<Duration> = None;
    let mut forgotten: Vec<usize> = Vec::new();
    let mut last_not_joined: Option<Failure> = None;

    for (idx, board) in session.boards.iter_mut().enumerate() {
        match poll_one_board(&board.selected, &mut board.tracker, &poll_ctx) {
            Ok(BoardPollOutcome::Loaded(loaded)) => {
                board.prefix = loaded.binding.prefix;
                board.last_projection = loaded.projection;
                board.freshness = loaded.freshness;
                for w in loaded.warnings {
                    emit_warning(w);
                }
                if let Some(hint) = loaded.next_wake_hint {
                    min_wake_hint = Some(min_wake_hint.map_or(hint, |cur| cur.min(hint)));
                }
            }
            Ok(BoardPollOutcome::Skipped { warning }) => {
                board.freshness = Freshness::Stale;
                if let Some(w) = warning {
                    emit_warning(w);
                }
            }
            Err(err) => {
                if err.exit_kind() == ExitKind::Interrupted || err.code == Code::Timeout {
                    return Err(err);
                }
                if err.code == Code::NotJoined {
                    if session.scope == BoardScope::Single {
                        return Err(err);
                    }
                    emit_warning(Failure::new(
                        Code::NotJoined,
                        format!(
                            "board {} was forgotten; stopping watch for it",
                            board.selected.alias
                        ),
                    ));
                    last_not_joined = Some(err);
                    forgotten.push(idx);
                    continue;
                }
                if session.scope == BoardScope::Single {
                    return Err(err);
                }
                emit_warning(err);
            }
        }
    }

    for idx in forgotten.into_iter().rev() {
        session.boards.remove(idx);
    }
    if session.boards.is_empty() {
        return Err(last_not_joined.unwrap_or_else(|| {
            Failure::new(Code::NotJoined, "all watched boards were forgotten")
        }));
    }
    session.next_wake_hint = min_wake_hint;
    Ok(())
}

pub(super) fn collect_session_events(
    session: &WatchSession,
) -> (Vec<WatchEvent>, SilentTrackMap, OwnedSyncMap) {
    let current_project = session.boards.first().and_then(|b| b.project.as_deref());
    let mut all_events: Vec<WatchEvent> = Vec::new();
    let mut silent_updates: SilentTrackMap = Vec::new();
    let mut owned_updates: OwnedSyncMap = Vec::new();

    for board in &session.boards {
        let collected = collect_board_events(
            &CollectBoardInput {
                alias: &board.selected.alias,
                prefix: &board.prefix,
                projection: &board.last_projection,
                caller: &board.caller,
                current_project,
                filter: &session.filter,
                stream_mode: session.stream_mode,
            },
            &board.watch_state,
        );
        all_events.extend(collected.events);
        if !collected.silent_tracks.is_empty() {
            silent_updates.push((board.key.clone(), collected.silent_tracks));
        }
        if !collected.owned_active_sync.is_empty() {
            owned_updates.push((board.key.clone(), collected.owned_active_sync));
        }
    }

    let ordered = order_event_groups(all_events, &session.filter);
    (ordered, silent_updates, owned_updates)
}

fn order_event_groups(events: Vec<WatchEvent>, filter: &WaitFilter) -> Vec<WatchEvent> {
    if events.len() <= 1 {
        return events;
    }
    let mut by_thread: BTreeMap<(String, EventId), Vec<WatchEvent>> = BTreeMap::new();
    for event in events {
        by_thread
            .entry((event.board_alias.clone(), event.thread_uid))
            .or_default()
            .push(event);
    }
    let mut groups: Vec<(InboxPriority, EventId, String, EventId, Vec<WatchEvent>)> = by_thread
        .into_iter()
        .filter_map(|((alias, tid), items)| {
            let earliest = items.iter().map(|e| e.sort_event_id).min()?;
            let priority = if *filter == WaitFilter::Inbox {
                items
                    .iter()
                    .map(|e| e.sort_priority)
                    .min()
                    .unwrap_or(InboxPriority::Elsewhere)
            } else {
                InboxPriority::Elsewhere
            };
            Some((priority, earliest, alias, tid, items))
        })
        .collect();
    groups.sort_unstable_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| a.1.cmp(&b.1))
            .then_with(|| a.2.cmp(&b.2))
            .then_with(|| a.3.cmp(&b.3))
    });
    groups.into_iter().flat_map(|g| g.4).collect()
}

pub(super) fn apply_silent_updates(
    session: &mut WatchSession,
    silent_updates: SilentTrackMap,
    owned_updates: OwnedSyncMap,
) {
    for (key, tracks) in silent_updates {
        if let Some(board) = session.boards.iter_mut().find(|b| b.key == key) {
            for (tid, state) in tracks {
                board
                    .watch_state
                    .watched_threads
                    .entry(tid)
                    .or_insert(state);
            }
        }
    }
    for (key, owned) in owned_updates {
        if let Some(board) = session.boards.iter_mut().find(|b| b.key == key) {
            for (tid, msg_ids) in owned {
                if let Some(tc) = board.watch_state.watched_threads.get_mut(&tid) {
                    for msg_uid in msg_ids {
                        tc.known_active_messages.insert(msg_uid);
                    }
                }
            }
        }
    }
}

pub(super) fn commit_flushed_event(
    session: &mut WatchSession,
    event: &WatchEvent,
    now: u64,
) -> Result<(), Failure> {
    let Some(board) = session.boards.iter_mut().find(|b| b.key == event.board_key) else {
        return Ok(());
    };
    let commit = session.cursor_handle.as_ref().map(|_| BoardAdvanceCommit {
        seed_state: board.watch_state.clone(),
        projection: Arc::clone(&board.last_projection),
        caller: board.caller.clone(),
        advances: vec![event.advance.clone()],
    });
    apply_watch_advance(
        &mut board.watch_state,
        &board.last_projection,
        &board.caller,
        &event.advance,
        now,
    );
    if let (Some(handle), Some(commit)) = (&session.cursor_handle, commit) {
        handle.persist_advances(
            &session.caller_binding,
            &session.filter,
            &[commit],
            now,
            &session.detached.failpoints,
        )?;
    }
    Ok(())
}

pub(super) fn build_batch_commits(
    session: &WatchSession,
    events: &[WatchEvent],
) -> Vec<BoardAdvanceCommit> {
    let mut by_board: BTreeMap<BoardKey, Vec<WatchAdvance>> = BTreeMap::new();
    for event in events {
        by_board
            .entry(event.board_key.clone())
            .or_default()
            .push(event.advance.clone());
    }
    session
        .boards
        .iter()
        .filter_map(|board| {
            let advances = by_board.remove(&board.key)?;
            Some(BoardAdvanceCommit {
                seed_state: board.watch_state.clone(),
                projection: Arc::clone(&board.last_projection),
                caller: board.caller.clone(),
                advances,
            })
        })
        .collect()
}
