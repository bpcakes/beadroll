mod cursor_codec;
mod cursor_file;
mod detect;
mod poll;
mod render;
mod session;
mod setup;

use std::sync::Arc;

use beadroll_core::code::Code;
use beadroll_core::id::EventId;
use beadroll_git::Deadline;

use super::{
    BoardCommandOutput, BoardContext, BoardScope, Freshness, StreamMode, WaitArgs, WaitTimeout,
    now_ms, select_boards,
};
use crate::commands::{Delivered, Failure, StreamSink, StreamWrite, Streamed};
use cursor_codec::{BoardKey, WaitCursorFile, WaitFilter};
use cursor_file::CursorFileHandle;
use detect::seed_board_watch_state;
use poll::{PollContext, check_wait_limits};
use render::{BatchReplyContext, encode_ndjson_line, render_batch_reply};
use session::{
    TrackedBoard, WatchSession, apply_silent_updates, build_batch_commits, collect_session_events,
    commit_flushed_event, poll_session_boards, wait_next_tick,
};
use setup::{PreparedBoard, compute_caller_binding, initial_prepare_boards, resolve_wait_filter};

pub(crate) fn wait(ctx: &BoardContext, args: WaitArgs) -> Result<BoardCommandOutput, Failure> {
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

    let selected = select_boards(ctx, &args.select)?;
    let scope = selected.scope;
    let poll_ctx = PollContext {
        detached: &ctx.detached,
        pull_mode: args.pull,
        scope,
        interval: args.interval,
        overall_deadline,
    };

    let init = initial_prepare_boards(
        ctx,
        selected.boards,
        &args,
        &poll_ctx,
        selected.skipped,
        selected.warnings,
    )?;
    let mut warnings = init.warnings;

    let (filter, after_anchor) = resolve_wait_filter(&init.prepared, &args)?;
    let caller_binding = compute_caller_binding(&init.prepared);
    let now = now_ms(&ctx.detached.clock);

    let loaded_file = match &cursor_handle {
        Some(handle) => handle.load(&caller_binding, &filter, overall_deadline, cancel)?,
        None => None,
    };

    let boards = build_tracked_boards(
        init.prepared,
        loaded_file.as_ref(),
        &filter,
        after_anchor,
        now,
    )?;

    let mut session = WatchSession {
        detached: Arc::clone(&ctx.detached),
        boards,
        scope,
        filter,
        caller_binding,
        cursor_handle,
        pull_mode: args.pull,
        interval: args.interval,
        overall_deadline,
        stream_mode: args.stream,
        skipped: init.skipped,
        next_wake_hint: init.next_wake_hint,
    };

    match args.stream {
        StreamMode::SingleBatch => run_single_batch(&mut session, &mut warnings),
        StreamMode::Stream => {
            let stream_git_env = ctx.detached.git.tighten_limits(overall_deadline, None);
            let streamed = Streamed::new(stream_git_env, move |sink| {
                run_stream_loop(&mut session, sink)
            });
            Ok(BoardCommandOutput::stream(streamed, warnings))
        }
    }
}

fn build_tracked_boards(
    prepared: Vec<PreparedBoard>,
    loaded_file: Option<&WaitCursorFile>,
    filter: &WaitFilter,
    after_anchor: Option<EventId>,
    now: u64,
) -> Result<Vec<TrackedBoard>, Failure> {
    let mut boards = Vec::with_capacity(prepared.len());
    for board in prepared {
        let key = BoardKey {
            store_id: board.binding.store_id.clone(),
            generation: board.binding.generation.clone(),
        };
        let watch_state = match loaded_file.and_then(|file| file.boards.get(&key).cloned()) {
            Some(existing) => {
                if existing.caller_key != board.caller.key() {
                    return Err(Failure::new(
                        Code::Validation,
                        format!(
                            "--cursor-file board entry caller {:?} does not match {:?}",
                            existing.caller_key,
                            board.caller.key()
                        ),
                    ));
                }
                existing
            }
            None => seed_board_watch_state(
                key.clone(),
                filter,
                after_anchor,
                &board.selected.store,
                &board.projection,
                &board.caller,
                now,
            )?,
        };
        boards.push(TrackedBoard {
            selected: board.selected,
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
    Ok(boards)
}

fn run_single_batch(
    session: &mut WatchSession,
    warnings: &mut Vec<Failure>,
) -> Result<BoardCommandOutput, Failure> {
    let mut first_cycle = true;
    loop {
        if !first_cycle {
            poll_session_boards(session, |w| warnings.push(w))?;
        }
        first_cycle = false;

        let (events, silent_updates, owned_updates) = collect_session_events(session);
        if !events.is_empty() {
            let now = now_ms(&session.detached.clock);
            let board_names: Vec<String> = session
                .boards
                .iter()
                .map(|b| b.selected.alias.clone())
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
                events: &events,
                filter: &session.filter,
                scope: session.scope,
                board_names: &board_names,
                single_handle,
                freshness,
                skipped: &session.skipped,
            });
            if let Some(handle) = session.cursor_handle.clone() {
                let commits = build_batch_commits(session, &events);
                let caller_binding = session.caller_binding.clone();
                let filter = session.filter.clone();
                let failpoints = session.detached.failpoints.clone();
                reply = reply.once_delivered(Some(Delivered::new(move || {
                    handle.persist_advances(&caller_binding, &filter, &commits, now, &failpoints)
                })));
            }
            return Ok(BoardCommandOutput::with_warnings(
                reply,
                std::mem::take(warnings),
            ));
        }

        apply_silent_updates(session, silent_updates, owned_updates);
        wait_next_tick(session)?;
    }
}

fn run_stream_loop(session: &mut WatchSession, sink: &mut dyn StreamSink) -> Result<(), Failure> {
    let mut first_cycle = true;
    loop {
        if !first_cycle {
            poll_session_boards(session, |w| sink.warn(&w))?;
        }
        first_cycle = false;

        let (events, silent_updates, owned_updates) = collect_session_events(session);
        for event in events {
            let line = encode_ndjson_line(&event)?;
            match sink.write_line(&line)? {
                StreamWrite::Closed => return Ok(()),
                StreamWrite::Written => {
                    let now = now_ms(&session.detached.clock);
                    commit_flushed_event(session, &event, now)?;
                }
            }
        }

        apply_silent_updates(session, silent_updates, owned_updates);
        wait_next_tick(session)?;
    }
}
