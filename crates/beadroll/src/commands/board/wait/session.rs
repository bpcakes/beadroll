mod recovery;

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::sync::Arc;
use std::time::Duration;

use beadroll_core::board::watch::{
    BoardKey, BoardWatchState, CollectBoardInput, WaitCursorFile, WaitFilter, WatchEvent,
    apply_owned_active_sync_in_memory, apply_watch_advance, collect_board_events,
};
use beadroll_core::board::{BoardCaller, BoardProjection, InboxPriority};
use beadroll_core::code::Code;
use beadroll_core::id::EventId;
use beadroll_git::{Deadline, redact_urls_in_text};
use beadroll_store::RegistryEntry;

use super::cursor_file::{BoardAdvanceCommit, BoardUpdates, BoundCursorFile, DeliveryCache};
use super::poll::{
    BackoffKind, BoardPollOutcome, PollContext, PollTracker, is_fatal_limit_error,
    poll_boards_parallel, sleep_poll_interval,
};
use super::setup::{PendingBoard, WaitBoardTarget};
use crate::commands::Failure;
use crate::commands::board::{
    BoardContext, BoardScope, Freshness, PullMode, SkippedBoard, StreamMode, WaitTimeout,
};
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
    pub(super) context: BoardContext,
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
    pub(super) timeout: WaitTimeout,
    pub(super) stream_mode: StreamMode,
    pub(super) skipped: Vec<SkippedBoard>,
    pub(super) next_wake_hint: Option<Duration>,
}

pub(super) type SessionUpdates = BTreeMap<BoardKey, BoardUpdates>;

pub(super) struct CollectedSession {
    pub(super) events: Vec<WatchEvent>,
    pub(super) silent: SessionUpdates,
}

pub(super) fn wait_next_tick(session: &WatchSession) -> Result<(), Failure> {
    let sleep_for = session
        .next_wake_hint
        .map_or(session.interval, |hint| hint.min(session.interval));
    let wake = Deadline::after(sleep_for);
    let cancel = session.context.detached.git.cancellation().map(Arc::as_ref);
    sleep_poll_interval(wake, session.overall_deadline, cancel).map_err(|mut err| {
        if err.code == Code::Timeout
            && let WaitTimeout::Finite(duration) = session.timeout
        {
            let target = match &session.filter {
                WaitFilter::All => "matching event".to_owned(),
                WaitFilter::Inbox => "inbox event".to_owned(),
                WaitFilter::Channel(ch) => format!("event in channel {ch}"),
                WaitFilter::Thread { thread_uid, .. } => format!("event on thread {thread_uid}"),
            };
            err.message =
                format!("board wait timed out after {duration:?} waiting for the next {target}");
        }
        err
    })
}

pub(super) fn poll_session_boards(
    session: &mut WatchSession,
    emit_warning: &mut dyn FnMut(&Failure),
) -> Result<(), Failure> {
    let detached = Arc::clone(&session.context.detached);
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
        .context
        .detached
        .git
        .tighten_limits(session.overall_deadline, None);
    let current_project = session.boards.first().and_then(|b| b.project.as_deref());
    let mut all_events: Vec<WatchEvent> = Vec::new();
    let mut silent = SessionUpdates::new();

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
            },
            &board.watch_state,
            || git_env.check().map_err(beadroll_store::Error::from),
        )?;
        all_events.extend(collected.events);
        if !collected.silent_tracks.is_empty() {
            silent.entry(board.key.clone()).or_default().silent_tracks = collected.silent_tracks;
        }
        if !collected.owned_active_sync.is_empty() {
            silent
                .entry(board.key.clone())
                .or_default()
                .owned_active_sync = collected.owned_active_sync;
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

impl TrackedBoard {
    fn apply_silent(&mut self, updates: &BoardUpdates) {
        updates.track_missing_threads(&mut self.watch_state);
        for (tid, items) in &updates.owned_active_sync {
            apply_owned_active_sync_in_memory(
                &mut self.watch_state,
                &self.last_projection,
                *tid,
                items,
            );
        }
    }

    fn commit(&self, updates: BoardUpdates) -> BoardAdvanceCommit {
        BoardAdvanceCommit {
            snapshot: self.tracker.snapshot.clone(),
            board_key: self.key.clone(),
            store_dir: self.target.entry.dir.clone(),
            caller: self.caller.clone(),
            updates,
        }
    }
}

pub(super) fn apply_silent_updates(
    session: &mut WatchSession,
    mut updates: SessionUpdates,
    now: u64,
) -> Result<(), Failure> {
    let mut disk_commits = Vec::new();
    for board in &mut session.boards {
        let Some(update) = updates.remove(&board.key) else {
            continue;
        };
        board.apply_silent(&update);
        if session.cursor_file.is_some() {
            disk_commits.push(board.commit(update));
        }
    }
    if let Some(bound) = &session.cursor_file {
        bound.persist_advances(now, &disk_commits, None, &mut DeliveryCache::default())?;
    }
    Ok(())
}

pub(super) fn commit_flushed_event(
    session: &mut WatchSession,
    event: WatchEvent,
    updates: &mut SessionUpdates,
    cache: &mut DeliveryCache,
    now: u64,
) -> Result<(), Failure> {
    let Some(board) = session.boards.iter_mut().find(|b| b.key == event.board_key) else {
        return Ok(());
    };
    let mut update = updates.remove(&board.key).unwrap_or_default();
    board.apply_silent(&update);
    apply_watch_advance(
        &mut board.watch_state,
        &board.last_projection,
        &board.caller,
        &event.advance,
        now,
    );
    if let Some(bound) = &session.cursor_file {
        update.advances.push(event.advance);
        bound.persist_advances(now, &[board.commit(update)], None, cache)?;
    }
    Ok(())
}

pub(super) fn build_batch_commits(
    session: &WatchSession,
    collected: CollectedSession,
) -> Vec<BoardAdvanceCommit> {
    let mut updates = collected.silent;
    for event in collected.events {
        updates
            .entry(event.board_key)
            .or_default()
            .advances
            .push(event.advance);
    }
    session
        .boards
        .iter()
        .filter_map(|board| {
            updates
                .remove(&board.key)
                .map(|update| board.commit(update))
        })
        .collect()
}
