use std::sync::Arc;
use std::time::Duration;

use beadroll_core::code::Code;
use beadroll_store::{BoardIdentityMode, RegistryEntry};

use super::super::cursor_codec::{BoardKey, BoardWatchState};
use super::super::cursor_file::CursorPersistCtx;
use super::super::detect::{SeedBoardInput, seed_board_watch_state};
use super::super::poll::{
    BackoffKind, BoardPollOutcome, LoadedBoard, PollContext, PollTracker, is_fatal_limit_error,
    open_board_with_limits, poll_boards_parallel,
};
use super::super::setup::PendingBoard;
use super::{TrackedBoard, WatchSession};
use crate::commands::Failure;
use crate::commands::board::{BoardContext, derive_identity_with_deadline, now_ms};

pub(super) fn retry_pending_boards(
    session: &mut WatchSession,
    poll_ctx: &PollContext<'_>,
    min_wake_hint: &mut Option<Duration>,
    emit_warning: &mut dyn FnMut(&Failure),
) -> Result<(), Failure> {
    let pending = std::mem::take(&mut session.pending_boards);
    let mut trackers: Vec<PollTracker> = pending.iter().map(|p| p.tracker.clone()).collect();
    let outcomes = {
        let mut items: Vec<(&str, &RegistryEntry, &mut PollTracker)> = pending
            .iter()
            .zip(trackers.iter_mut())
            .map(|(p, tr)| (p.target.alias.as_str(), &p.target.entry, tr))
            .collect();
        poll_boards_parallel(&mut items, poll_ctx)
    };

    let board_ctx = BoardContext {
        original: Arc::clone(&session.original),
        detached: Arc::clone(&session.detached),
        terminal: session.terminal,
        actor_flag: session.actor_flag.clone(),
        parent_pid: session.parent_pid,
    };
    let mut still_pending = Vec::new();
    let mut newly_seeded = Vec::new();
    let now = now_ms(&session.detached.clock);

    for ((mut item, tracker), outcome) in pending.into_iter().zip(trackers).zip(outcomes) {
        item.tracker = tracker;
        match outcome {
            Ok(BoardPollOutcome::Loaded(loaded)) => {
                match promote_pending_board(session, &board_ctx, item, *loaded, now, emit_warning)?
                {
                    PromoteOutcome::Promoted { tracked, wake_hint } => {
                        if let Some(hint) = wake_hint {
                            *min_wake_hint = Some(min_wake_hint.map_or(hint, |cur| cur.min(hint)));
                        }
                        newly_seeded.push(tracked.watch_state.clone());
                        session.skipped.retain(|s| s.board != tracked.target.alias);
                        session.boards.push(*tracked);
                    }
                    PromoteOutcome::RetryLater(item) => still_pending.push(item),
                    PromoteOutcome::DropForgotten => {}
                }
            }
            Ok(BoardPollOutcome::Unavailable { warning, .. }) => {
                if let Some(w) = warning {
                    emit_warning(&w);
                }
                still_pending.push(item);
            }
            Err(err) => {
                if is_fatal_limit_error(&err, session.overall_deadline) {
                    return Err(err);
                }
                if err.code != Code::NotJoined {
                    item.tracker
                        .record_backoff(session.interval, BackoffKind::NonTransient);
                    still_pending.push(item);
                }
            }
        }
    }

    session.pending_boards = still_pending;
    if !newly_seeded.is_empty()
        && let Some(bound) = &session.cursor_file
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
        let refs: Vec<&BoardWatchState> = newly_seeded.iter().collect();
        bound
            .handle
            .persist_missing_baselines(&persist_ctx, &refs)?;
    }
    Ok(())
}

enum PromoteOutcome {
    Promoted {
        tracked: Box<TrackedBoard>,
        wake_hint: Option<Duration>,
    },
    RetryLater(PendingBoard),
    DropForgotten,
}

fn promote_pending_board(
    session: &WatchSession,
    board_ctx: &BoardContext,
    mut item: PendingBoard,
    loaded: LoadedBoard,
    now: u64,
    emit_warning: &mut dyn FnMut(&Failure),
) -> Result<PromoteOutcome, Failure> {
    for w in &loaded.warnings {
        emit_warning(w);
    }
    let identity = match derive_identity_with_deadline(
        board_ctx,
        item.target.entry.handle.as_deref(),
        item.target.machine_handle.as_deref(),
        loaded.binding.replica,
        session.as_handle.as_deref(),
        BoardIdentityMode::Read,
        session.overall_deadline,
    ) {
        Ok(id) => id,
        Err(err) => {
            if is_fatal_limit_error(&err, session.overall_deadline) {
                return Err(err);
            }
            item.tracker
                .record_backoff(session.interval, BackoffKind::NonTransient);
            return Ok(PromoteOutcome::RetryLater(item));
        }
    };
    let key = BoardKey {
        store_id: loaded.binding.store_id.clone(),
        generation: loaded.binding.generation.clone(),
    };
    let store = match open_board_with_limits(
        &session.detached,
        &item.target.entry,
        session.overall_deadline,
        None,
    ) {
        Ok(s) => s,
        Err(err) => {
            if is_fatal_limit_error(&err, session.overall_deadline) {
                return Err(err);
            }
            if err.code == Code::NotJoined {
                return Ok(PromoteOutcome::DropForgotten);
            }
            item.tracker
                .record_backoff(session.interval, BackoffKind::NonTransient);
            return Ok(PromoteOutcome::RetryLater(item));
        }
    };
    let watch_state = match session
        .loaded_file
        .as_ref()
        .and_then(|file| file.boards.get(&key).cloned())
    {
        Some(existing) => {
            if existing.caller_key != identity.caller.key() {
                return Err(Failure::new(
                    Code::Validation,
                    format!(
                        "--cursor-file board entry caller {:?} does not match {:?}",
                        existing.caller_key,
                        identity.caller.key()
                    ),
                ));
            }
            existing
        }
        None => match seed_board_watch_state(SeedBoardInput {
            key: key.clone(),
            filter: &session.filter,
            after_anchor: None,
            anchor_projection: None,
            store: &store,
            projection: &loaded.projection,
            caller: &identity.caller,
            current_project: identity.project.as_deref(),
            now_ms: now,
        }) {
            Ok(seeded) => seeded,
            Err(err) => {
                if is_fatal_limit_error(&err, session.overall_deadline) {
                    return Err(err);
                }
                item.tracker
                    .record_backoff(session.interval, BackoffKind::NonTransient);
                return Ok(PromoteOutcome::RetryLater(item));
            }
        },
    };
    Ok(PromoteOutcome::Promoted {
        tracked: Box::new(TrackedBoard {
            target: item.target,
            key,
            prefix: loaded.binding.prefix,
            caller: identity.caller,
            handle: identity.actor.name,
            project: identity.project,
            watch_state,
            last_projection: loaded.projection,
            tracker: item.tracker,
            freshness: loaded.freshness,
        }),
        wake_hint: loaded.next_wake_hint,
    })
}
