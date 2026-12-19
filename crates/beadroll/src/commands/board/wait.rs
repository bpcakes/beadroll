mod cursor_file;
mod poll;
mod render;
mod session;
mod setup;

use std::sync::Arc;

use beadroll_core::board::BoardProjection;
use beadroll_core::board::watch::{
    BoardKey, BoardWatchState, SeedBoardInput, WaitCursorFile, WaitFilter, WatchBaseline,
    seed_board_watch_state,
};
use beadroll_core::code::Code;
use beadroll_core::id::EventId;
use beadroll_git::{Deadline, redact_urls_in_text};

use super::{
    BoardCommandOutput, BoardContext, BoardScope, Freshness, SkippedBoard, StreamMode, WaitArgs,
    WaitTimeout, now_ms,
};
use crate::commands::{Delivered, Failure, StreamSink, StreamWrite, Streamed};
use cursor_file::{
    BoundCursorFile, CursorFileHandle, DeliveryCache, PerBoardFallback, compute_caller_binding,
};
use poll::{
    BackoffKind, PollContext, check_wait_limits, is_fatal_limit_error, open_board_with_limits,
};
use render::{BatchReplyContext, encode_ndjson_line, render_batch_reply};
use session::{
    TrackedBoard, WatchSession, apply_silent_updates, build_batch_commits, collect_session_events,
    commit_flushed_event, poll_session_boards, wait_next_tick,
};
use setup::{
    PendingBoard, PreparedBoard, initial_prepare_boards, resolve_wait_filter, select_wait_targets,
};

pub(crate) fn wait(
    ctx: &BoardContext,
    args: WaitArgs,
    emit_warning: &mut dyn FnMut(&Failure),
) -> Result<BoardCommandOutput, Failure> {
    let overall_deadline = match args.timeout {
        WaitTimeout::Finite(duration) => Deadline::after(duration).min(ctx.detached.git.deadline()),
        WaitTimeout::Infinite => ctx.detached.git.deadline(),
    };
    let cancel = ctx.detached.git.cancellation().map(Arc::as_ref);
    check_wait_limits(overall_deadline, cancel)?;

    let cursor_handle = args
        .cursor_file
        .as_deref()
        .map(|raw| CursorFileHandle::resolve(raw, &ctx.original.cwd, &ctx.detached))
        .transpose()?;

    let selected = select_wait_targets(ctx, &args.select)?;
    let scope = selected.scope;
    let poll_ctx = PollContext {
        detached: &ctx.detached,
        pull_mode: args.pull,
        scope,
        interval: args.interval,
        overall_deadline,
    };

    let mut init = initial_prepare_boards(ctx, selected.targets, &args, &poll_ctx, emit_warning)?;
    let resolved = resolve_wait_filter(&ctx.detached, &mut init.prepared, &args, overall_deadline)?;
    let now = now_ms(&ctx.detached.clock);
    let cursor_file = bind_cursor_file(
        ctx,
        cursor_handle,
        &init,
        args.as_handle.as_deref(),
        selected.machine_handle.as_deref(),
        &resolved.filter,
        overall_deadline,
    )?;

    let loaded_file = match &cursor_file {
        Some(bound) => bound.load()?,
        None => None,
    };

    let boards = build_tracked_boards(BuildTrackedInput {
        detached: &ctx.detached,
        prepared: init.prepared,
        loaded_file: loaded_file.as_ref(),
        filter: &resolved.filter,
        anchor: resolved
            .after_anchor
            .zip(resolved.anchor_projection.as_ref()),
        scope,
        interval: args.interval,
        overall_deadline,
        now,
        pending: &mut init.pending,
        skipped: &mut init.skipped,
        emit_warning,
    })?;

    if let Some(bound) = &cursor_file {
        bound.persist_missing_baselines(boards.iter().map(|b| &b.watch_state))?;
    }

    ctx.detached.failpoints.hit("wait.after-initial-seed");

    let mut session = WatchSession {
        context: ctx.clone(),
        as_handle: args.as_handle,
        boards,
        pending_boards: init.pending,
        loaded_file,
        scope,
        filter: resolved.filter,
        cursor_file,
        pull_mode: args.pull,
        interval: args.interval,
        overall_deadline,
        stream_mode: args.stream,
        skipped: init.skipped,
        next_wake_hint: init.next_wake_hint,
    };

    match args.stream {
        StreamMode::SingleBatch => run_single_batch(&mut session, emit_warning),
        StreamMode::Stream => {
            let stream_git_env = ctx.detached.git.tighten_limits(overall_deadline, None);
            let streamed = Streamed::new(stream_git_env, move |sink| {
                run_stream_loop(&mut session, sink)
            });
            Ok(BoardCommandOutput::stream(streamed, Vec::new()))
        }
    }
}

fn bind_cursor_file(
    ctx: &BoardContext,
    cursor_handle: Option<CursorFileHandle>,
    init: &setup::InitialPreparation,
    as_handle: Option<&std::ffi::OsStr>,
    machine_handle: Option<&str>,
    filter: &WaitFilter,
    overall_deadline: Deadline,
) -> Result<Option<BoundCursorFile>, Failure> {
    let Some(handle) = cursor_handle else {
        return Ok(None);
    };
    let has_per_board = init
        .prepared
        .iter()
        .any(|b| b.target.entry.handle.is_some())
        || init.pending.iter().any(|p| p.target.entry.handle.is_some());
    let fallback = if has_per_board {
        PerBoardFallback::Allow
    } else {
        PerBoardFallback::Deny
    };
    let caller_binding =
        compute_caller_binding(ctx, as_handle, machine_handle, fallback, overall_deadline)?;
    Ok(Some(handle.bind(
        caller_binding,
        filter,
        Arc::clone(&ctx.detached),
        overall_deadline,
    )))
}

struct BuildTrackedInput<'a> {
    detached: &'a beadroll_store::Settings,
    prepared: Vec<PreparedBoard>,
    loaded_file: Option<&'a WaitCursorFile>,
    filter: &'a WaitFilter,
    anchor: Option<(EventId, &'a BoardProjection)>,
    scope: BoardScope,
    interval: std::time::Duration,
    overall_deadline: Deadline,
    now: u64,
    pending: &'a mut Vec<PendingBoard>,
    skipped: &'a mut Vec<SkippedBoard>,
    emit_warning: &'a mut dyn FnMut(&Failure),
}

fn build_tracked_boards(mut input: BuildTrackedInput<'_>) -> Result<Vec<TrackedBoard>, Failure> {
    let prepared = std::mem::take(&mut input.prepared);
    let mut boards = Vec::with_capacity(prepared.len());
    let mut first_seed_err: Option<Failure> = None;
    for board in prepared {
        let key = BoardKey {
            store_id: board.binding.store_id.clone(),
            generation: board.binding.generation.clone(),
        };
        let watch_state = match seed_or_load_board(&input, &board, &key) {
            Ok(state) => state,
            Err(SeedBoardErr::Fatal(err)) => return Err(err),
            Err(SeedBoardErr::BoardLocal(err)) => {
                skip_seed_board(
                    board,
                    err,
                    input.interval,
                    input.pending,
                    input.skipped,
                    &mut first_seed_err,
                    input.emit_warning,
                );
                continue;
            }
        };
        boards.push(TrackedBoard {
            target: board.target,
            key,
            prefix: board.binding.prefix,
            caller: board.caller,
            handle: board.handle,
            project: board.project,
            watch_state,
            last_projection: board.projection,
            tracker: board.tracker,
            freshness: board.freshness,
        });
    }
    if boards.is_empty()
        && let Some(err) = first_seed_err
    {
        return Err(err);
    }
    Ok(boards)
}

enum SeedBoardErr {
    Fatal(Failure),
    BoardLocal(Failure),
}

fn seed_or_load_board(
    input: &BuildTrackedInput<'_>,
    board: &PreparedBoard,
    key: &BoardKey,
) -> Result<BoardWatchState, SeedBoardErr> {
    if let Some(existing) = input
        .loaded_file
        .and_then(|file| file.boards.get(key).cloned())
    {
        existing
            .validate_caller(board.caller.key())
            .map_err(|err| SeedBoardErr::Fatal(err.into()))?;
        return Ok(existing);
    }
    let classify = |err: Failure| {
        if is_fatal_limit_error(&err, input.overall_deadline) || input.scope == BoardScope::Single {
            SeedBoardErr::Fatal(err)
        } else {
            SeedBoardErr::BoardLocal(err)
        }
    };
    let store = open_board_with_limits(
        input.detached,
        &board.target.entry,
        input.overall_deadline,
        None,
    )
    .map_err(&classify)?;
    seed_watch(
        &store,
        input.filter,
        input.anchor,
        SeedBoardInput {
            key: key.clone(),
            projection: &board.projection,
            caller: &board.caller,
            current_project: board.project.as_deref(),
            now_ms: input.now,
        },
    )
    .map_err(classify)
}

fn seed_watch(
    store: &beadroll_store::BoardStore,
    filter: &WaitFilter,
    anchor: Option<(EventId, &BoardProjection)>,
    input: SeedBoardInput<'_>,
) -> Result<BoardWatchState, Failure> {
    let baseline = match (filter, anchor) {
        (WaitFilter::Thread { thread_uid, .. }, Some((anchor_uid, projection))) => {
            WatchBaseline::After {
                thread_uid: *thread_uid,
                anchor_uid,
                projection,
            }
        }
        (WaitFilter::Inbox, _) => WatchBaseline::Inbox(beadroll_store::load_board_cursor_readonly(
            store,
            input.projection,
            input.caller,
            input.now_ms,
        )?),
        _ => WatchBaseline::Current(filter),
    };
    Ok(seed_board_watch_state(input, baseline))
}

fn skip_seed_board(
    mut board: PreparedBoard,
    err: Failure,
    interval: std::time::Duration,
    pending: &mut Vec<PendingBoard>,
    skipped: &mut Vec<SkippedBoard>,
    first_err: &mut Option<Failure>,
    emit_warning: &mut dyn FnMut(&Failure),
) {
    let message = redact_urls_in_text(&err.message);
    (emit_warning)(&Failure::new(
        err.code,
        format!("skipping board {}: {message}", board.target.alias),
    ));
    skipped.push(SkippedBoard {
        board: board.target.alias.clone(),
        code: err.code,
        message,
    });
    if err.code != Code::NotJoined {
        board
            .tracker
            .record_backoff(interval, BackoffKind::NonTransient);
        board.tracker.last_warned_code = Some(err.code);
        pending.push(PendingBoard {
            target: board.target,
            tracker: board.tracker,
        });
    }
    if first_err.is_none() {
        *first_err = Some(err);
    }
}

fn run_single_batch(
    session: &mut WatchSession,
    emit_warning: &mut dyn FnMut(&Failure),
) -> Result<BoardCommandOutput, Failure> {
    let mut first_cycle = true;
    loop {
        if !first_cycle {
            poll_session_boards(session, emit_warning)?;
        }
        first_cycle = false;

        let collected = collect_session_events(session)?;
        let now = now_ms(&session.context.detached.clock);
        if !collected.events.is_empty() {
            let cancel = session.context.detached.git.cancellation().map(Arc::as_ref);
            check_wait_limits(session.overall_deadline, cancel)?;
            let board_names: Vec<String> = session
                .boards
                .iter()
                .map(|b| b.target.alias.clone())
                .collect();
            let single_handle = (session.scope == BoardScope::Single)
                .then(|| session.boards.first().map(|b| b.handle.as_str()))
                .flatten();
            let freshness = if session.boards.iter().any(|b| b.freshness.is_stale()) {
                Freshness::Stale
            } else {
                Freshness::Fresh
            };
            let mut reply = render_batch_reply(&BatchReplyContext {
                events: &collected.events,
                filter: &session.filter,
                scope: session.scope,
                board_names: &board_names,
                single_handle,
                freshness,
                skipped: &session.skipped,
            });
            if let Some(bound) = session.cursor_file.take() {
                let commits = build_batch_commits(session, collected);
                let limits = session
                    .context
                    .detached
                    .git
                    .tighten_limits(session.overall_deadline, None);
                reply = reply.once_delivered(Some(Delivered::new(move || {
                    bound.persist_advances(
                        now,
                        &commits,
                        Some(&limits),
                        &mut DeliveryCache::default(),
                    )
                })));
            }
            let mut output = BoardCommandOutput::ok(reply);
            output.output_deadline = session.overall_deadline;
            return Ok(output);
        }

        apply_silent_updates(session, collected.silent, now)?;
        wait_next_tick(session)?;
    }
}

fn run_stream_loop(session: &mut WatchSession, sink: &mut dyn StreamSink) -> Result<(), Failure> {
    let mut first_cycle = true;
    loop {
        if !first_cycle {
            poll_session_boards(session, &mut |w| sink.warn(w))?;
        }
        first_cycle = false;

        let mut collected = collect_session_events(session)?;
        let mut cache = if session.cursor_file.is_some() {
            DeliveryCache::for_events(&collected.events)
        } else {
            DeliveryCache::default()
        };
        for event in collected.events {
            let line = encode_ndjson_line(&event)?;
            match sink.write_line(&line)? {
                StreamWrite::Closed => return Ok(()),
                StreamWrite::Written => {
                    let now = now_ms(&session.context.detached.clock);
                    commit_flushed_event(session, event, &mut collected.silent, &mut cache, now)?;
                }
            }
        }
        drop(cache);

        let now = now_ms(&session.context.detached.clock);
        apply_silent_updates(session, collected.silent, now)?;
        wait_next_tick(session)?;
    }
}
