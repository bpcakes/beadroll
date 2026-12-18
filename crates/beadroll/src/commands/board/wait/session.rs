mod recovery;

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::sync::Arc;
use std::time::Duration;

use beadroll_core::board::{BoardCaller, BoardProjection, InboxPriority};
use beadroll_core::code::Code;
use beadroll_core::id::EventId;
use beadroll_git::{Deadline, redact_urls_in_text};
use beadroll_store::{RegistryEntry, Settings, TerminalPresence};

use super::cursor_codec::{
    BoardKey, BoardWatchState, WaitCursorFile, WaitFilter, WatchedThreadState,
};
use super::cursor_file::{BoardAdvanceCommit, BoundCursorFile, CursorPersistCtx};
use super::detect::{
    CollectBoardInput, OwnedActiveSync, SilentOpDelivery, WatchAdvance, WatchEvent,
    apply_owned_active_sync_in_memory, apply_silent_op_delivery, apply_watch_advance,
    collect_board_events,
};
use super::poll::{
    BackoffKind, BoardPollOutcome, PollContext, PollTracker, is_fatal_limit_error,
    poll_boards_parallel, sleep_poll_interval,
};
use super::setup::{PendingBoard, WaitBoardTarget};
use crate::commands::Failure;
use crate::commands::board::{BoardScope, Freshness, PullMode, SkippedBoard, StreamMode};
use recovery::retry_pending_boards;

pub(super) struct TrackedBoard {
    pub(super) target: WaitBoardTarget,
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
    pub(super) original: Arc<Settings>,
    pub(super) detached: Arc<Settings>,
    pub(super) terminal: TerminalPresence,
    pub(super) actor_flag: Option<OsString>,
    pub(super) parent_pid: u32,
    pub(super) as_handle: Option<OsString>,
    pub(super) boards: Vec<TrackedBoard>,
    pub(super) pending_boards: Vec<PendingBoard>,
    pub(super) loaded_file: Option<WaitCursorFile>,
    pub(super) scope: BoardScope,
    pub(super) filter: WaitFilter,
    pub(super) cursor_file: Option<BoundCursorFile>,
    pub(super) pull_mode: PullMode,
    pub(super) interval: Duration,
    pub(super) overall_deadline: Deadline,
    pub(super) stream_mode: StreamMode,
    pub(super) skipped: Vec<SkippedBoard>,
    pub(super) next_wake_hint: Option<Duration>,
}

pub(super) type SilentTrackMap = BTreeMap<BoardKey, Vec<(EventId, WatchedThreadState)>>;
pub(super) type OwnedSyncMap = BTreeMap<BoardKey, Vec<(EventId, Vec<OwnedActiveSync>)>>;
pub(super) type SilentOpMap = BTreeMap<BoardKey, Vec<SilentOpDelivery>>;

#[derive(Default)]
pub(super) struct SilentUpdates {
    pub(super) silent_tracks: SilentTrackMap,
    pub(super) owned_active_sync: OwnedSyncMap,
    pub(super) silent_op_deliveries: SilentOpMap,
}

pub(super) struct CollectedSession {
    pub(super) events: Vec<WatchEvent>,
    pub(super) silent: SilentUpdates,
}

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
    emit_warning: &mut dyn FnMut(&Failure),
) -> Result<(), Failure> {
    let detached = Arc::clone(&session.detached);
    let poll_ctx = PollContext {
        detached: &detached,
        pull_mode: session.pull_mode,
        scope: session.scope,
        interval: session.interval,
        overall_deadline: session.overall_deadline,
    };

    let active_outcomes = {
        let mut items: Vec<(&str, &RegistryEntry, &mut PollTracker)> = session
            .boards
            .iter_mut()
            .map(|b| (b.target.alias.as_str(), &b.target.entry, &mut b.tracker))
            .collect();
        poll_boards_parallel(&mut items, &poll_ctx)
    };

    let mut min_wake_hint: Option<Duration> = None;
    let mut forgotten: Vec<usize> = Vec::new();
    let mut last_not_joined: Option<Failure> = None;

    for (idx, (board, outcome)) in session.boards.iter_mut().zip(active_outcomes).enumerate() {
        match outcome {
            Ok(BoardPollOutcome::Loaded(loaded)) => {
                board.prefix = loaded.binding.prefix;
                board.last_projection = loaded.projection;
                board.freshness = loaded.freshness;
                for w in &loaded.warnings {
                    emit_warning(w);
                }
                if let Some(hint) = loaded.next_wake_hint {
                    min_wake_hint = Some(min_wake_hint.map_or(hint, |cur| cur.min(hint)));
                }
            }
            Ok(BoardPollOutcome::Unavailable { warning, .. }) => {
                board.freshness = Freshness::Stale;
                if let Some(w) = warning {
                    emit_warning(&w);
                }
            }
            Err(err) => {
                if is_fatal_limit_error(&err, session.overall_deadline) {
                    return Err(err);
                }
                if err.code == Code::NotJoined {
                    if session.scope == BoardScope::Single {
                        return Err(err);
                    }
                    emit_warning(&Failure::new(
                        Code::NotJoined,
                        format!(
                            "board {} was forgotten; stopping watch for it",
                            board.target.alias
                        ),
                    ));
                    last_not_joined = Some(err);
                    forgotten.push(idx);
                    continue;
                }
                if session.scope == BoardScope::Single {
                    return Err(err);
                }
                board
                    .tracker
                    .record_backoff(session.interval, BackoffKind::NonTransient);
                let msg = format!(
                    "board {} error ({}): {}",
                    board.target.alias,
                    err.code.as_str(),
                    redact_urls_in_text(&err.message)
                );
                if let Some(w) = board.tracker.dedupe_warning(err.code, msg) {
                    emit_warning(&w);
                }
            }
        }
    }

    for idx in forgotten.into_iter().rev() {
        session.boards.remove(idx);
    }

    if !session.pending_boards.is_empty() {
        retry_pending_boards(session, &poll_ctx, &mut min_wake_hint, emit_warning)?;
    }

    if session.boards.is_empty() && session.pending_boards.is_empty() {
        return Err(last_not_joined.unwrap_or_else(|| {
            Failure::new(Code::NotJoined, "all watched boards were forgotten")
        }));
    }
    session.next_wake_hint = min_wake_hint;
    Ok(())
}

pub(super) fn collect_session_events(session: &WatchSession) -> Result<CollectedSession, Failure> {
    let git_env = session
        .detached
        .git
        .tighten_limits(session.overall_deadline, None);
    let current_project = session.boards.first().and_then(|b| b.project.as_deref());
    let mut all_events: Vec<WatchEvent> = Vec::new();
    let mut silent = SilentUpdates::default();

    for board in &session.boards {
        let collected = collect_board_events(
            &CollectBoardInput {
                alias: &board.target.alias,
                prefix: &board.prefix,
                projection: &board.last_projection,
                caller: &board.caller,
                current_project,
                filter: &session.filter,
                stream_mode: session.stream_mode,
                git_env: &git_env,
            },
            &board.watch_state,
        )?;
        all_events.extend(collected.events);
        if !collected.silent_tracks.is_empty() {
            silent
                .silent_tracks
                .insert(board.key.clone(), collected.silent_tracks);
        }
        if !collected.owned_active_sync.is_empty() {
            silent
                .owned_active_sync
                .insert(board.key.clone(), collected.owned_active_sync);
        }
        if !collected.silent_op_deliveries.is_empty() {
            silent
                .silent_op_deliveries
                .insert(board.key.clone(), collected.silent_op_deliveries);
        }
    }

    let ordered = order_event_groups(all_events, &session.filter);
    Ok(CollectedSession {
        events: ordered,
        silent,
    })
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
    mut updates: SilentUpdates,
    now: u64,
) -> Result<(), Failure> {
    let mut disk_commits: Vec<BoardAdvanceCommit> = Vec::new();
    for board in &mut session.boards {
        let silent = updates.silent_tracks.remove(&board.key).unwrap_or_default();
        let owned = updates
            .owned_active_sync
            .remove(&board.key)
            .unwrap_or_default();
        let ops = updates
            .silent_op_deliveries
            .remove(&board.key)
            .unwrap_or_default();
        if silent.is_empty() && owned.is_empty() && ops.is_empty() {
            continue;
        }
        for (tid, state) in &silent {
            board
                .watch_state
                .watched_threads
                .entry(*tid)
                .or_insert_with(|| state.clone());
        }
        for (tid, items) in &owned {
            apply_owned_active_sync_in_memory(
                &mut board.watch_state,
                &board.last_projection,
                *tid,
                items,
            );
        }
        for item in &ops {
            apply_silent_op_delivery(
                &mut board.watch_state,
                &board.last_projection,
                &board.caller,
                now,
                item,
            );
        }
        if session.cursor_file.is_some() {
            disk_commits.push(BoardAdvanceCommit {
                board_key: board.key.clone(),
                store_dir: board.target.entry.dir.clone(),
                detached: Arc::clone(&session.detached),
                caller: board.caller.clone(),
                advances: Vec::new(),
                silent_tracks: silent,
                owned_active_sync: owned,
                silent_op_deliveries: ops,
                fallback_seed: None,
            });
        }
    }
    if let Some(bound) = &session.cursor_file
        && !disk_commits.is_empty()
    {
        let cancel = session.detached.git.cancellation().map(Arc::as_ref);
        let persist_ctx = CursorPersistCtx {
            expected_caller: &bound.caller_binding,
            expected_filter: &session.filter,
            now_ms: now,
            deadline: session.overall_deadline,
            cancel,
            failpoints: &session.detached.failpoints,
        };
        bound.handle.persist_advances(&persist_ctx, &disk_commits)?;
    }
    Ok(())
}

pub(super) fn commit_flushed_event(
    session: &mut WatchSession,
    event: &WatchEvent,
    updates: &mut SilentUpdates,
    now: u64,
) -> Result<(), Failure> {
    let Some(board) = session.boards.iter_mut().find(|b| b.key == event.board_key) else {
        return Ok(());
    };
    let silent = updates.silent_tracks.remove(&board.key).unwrap_or_default();
    let owned = updates
        .owned_active_sync
        .remove(&board.key)
        .unwrap_or_default();
    let ops = updates
        .silent_op_deliveries
        .remove(&board.key)
        .unwrap_or_default();
    for (tid, state) in &silent {
        board
            .watch_state
            .watched_threads
            .entry(*tid)
            .or_insert_with(|| state.clone());
    }
    for (tid, items) in &owned {
        apply_owned_active_sync_in_memory(
            &mut board.watch_state,
            &board.last_projection,
            *tid,
            items,
        );
    }
    for item in &ops {
        apply_silent_op_delivery(
            &mut board.watch_state,
            &board.last_projection,
            &board.caller,
            now,
            item,
        );
    }
    apply_watch_advance(
        &mut board.watch_state,
        &board.last_projection,
        &board.caller,
        &event.advance,
        now,
    );
    if let Some(bound) = &session.cursor_file {
        let commit = BoardAdvanceCommit {
            board_key: board.key.clone(),
            store_dir: board.target.entry.dir.clone(),
            detached: Arc::clone(&session.detached),
            caller: board.caller.clone(),
            advances: vec![event.advance.clone()],
            silent_tracks: silent,
            owned_active_sync: owned,
            silent_op_deliveries: ops,
            fallback_seed: None,
        };
        let cancel = session.detached.git.cancellation().map(Arc::as_ref);
        let persist_ctx = CursorPersistCtx {
            expected_caller: &bound.caller_binding,
            expected_filter: &session.filter,
            now_ms: now,
            deadline: session.overall_deadline,
            cancel,
            failpoints: &session.detached.failpoints,
        };
        bound.handle.persist_advances(&persist_ctx, &[commit])?;
    }
    Ok(())
}

pub(super) fn build_batch_commits(
    session: &WatchSession,
    events: &[WatchEvent],
    mut updates: SilentUpdates,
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
            let advances = by_board.remove(&board.key).unwrap_or_default();
            let silent = updates.silent_tracks.remove(&board.key).unwrap_or_default();
            let owned = updates
                .owned_active_sync
                .remove(&board.key)
                .unwrap_or_default();
            let ops = updates
                .silent_op_deliveries
                .remove(&board.key)
                .unwrap_or_default();
            if advances.is_empty() && silent.is_empty() && owned.is_empty() && ops.is_empty() {
                return None;
            }
            Some(BoardAdvanceCommit {
                board_key: board.key.clone(),
                store_dir: board.target.entry.dir.clone(),
                detached: Arc::clone(&session.detached),
                caller: board.caller.clone(),
                advances,
                silent_tracks: silent,
                owned_active_sync: owned,
                silent_op_deliveries: ops,
                fallback_seed: None,
            })
        })
        .collect()
}
