use std::sync::Arc;
use std::time::Duration;

use beadroll_core::board::{BoardCaller, BoardProjection, IdLookupError, TargetMatch};
use beadroll_core::code::Code;
use beadroll_core::id::{EventId, ReplicaId};
use beadroll_core::json::{Fields, Value};
use beadroll_git::{Deadline, redact_urls_in_text};
use beadroll_store::{
    BoardBinding, BoardIdentityMode, BoardRegistry, RegistryEntry,
    load_board_snapshot_with_anchor_readonly,
};

use super::cursor_codec::WaitFilter;
use super::poll::{
    BackoffKind, BoardPollOutcome, PollContext, PollTracker, is_fatal_limit_error,
    open_board_with_limits, poll_boards_parallel,
};
use crate::commands::Failure;
use crate::commands::board::read::{resolve_auto_target, resolve_thread_id_or_fail};
use crate::commands::board::{
    BoardContext, BoardScope, BoardSelect, Freshness, SkippedBoard, WaitArgs, WaitTarget,
    derive_identity_with_deadline, select_board,
};

pub(super) struct WaitBoardTarget {
    pub(super) alias: String,
    pub(super) entry: RegistryEntry,
    pub(super) machine_handle: Option<String>,
}

pub(super) struct PendingBoard {
    pub(super) target: WaitBoardTarget,
    pub(super) tracker: PollTracker,
}

pub(super) struct PreparedBoard {
    pub(super) target: WaitBoardTarget,
    pub(super) binding: BoardBinding,
    pub(super) projection: Arc<BoardProjection>,
    pub(super) caller: BoardCaller,
    pub(super) handle: String,
    pub(super) project: Option<String>,
    pub(super) tracker: PollTracker,
    pub(super) freshness: Freshness,
}

pub(super) struct InitialPreparation {
    pub(super) prepared: Vec<PreparedBoard>,
    pub(super) pending: Vec<PendingBoard>,
    pub(super) skipped: Vec<SkippedBoard>,
    pub(super) next_wake_hint: Option<Duration>,
}

pub(super) struct SelectedWaitTargets {
    pub(super) scope: BoardScope,
    pub(super) machine_handle: Option<String>,
    pub(super) targets: Vec<WaitBoardTarget>,
}

pub(super) fn select_wait_targets(
    ctx: &BoardContext,
    select: &BoardSelect,
) -> Result<SelectedWaitTargets, Failure> {
    match select {
        BoardSelect::Single(flag) => {
            let selected = select_board(ctx, flag.as_deref())?;
            Ok(SelectedWaitTargets {
                scope: BoardScope::Single,
                machine_handle: selected.machine_handle.clone(),
                targets: vec![WaitBoardTarget {
                    alias: selected.alias,
                    entry: selected.entry,
                    machine_handle: selected.machine_handle,
                }],
            })
        }
        BoardSelect::All => {
            let registry = BoardRegistry::read_and_cleanup(&ctx.detached)?;
            if registry.boards.is_empty() {
                return Err(Failure::new(
                    Code::NotJoined,
                    "no boards joined; run `bead board init --remote URL` or `bead board join REMOTE`",
                ));
            }
            let machine_handle = registry.handle.clone();
            let targets = registry
                .boards
                .into_iter()
                .map(|(alias, entry)| WaitBoardTarget {
                    alias,
                    entry,
                    machine_handle: registry.handle.clone(),
                })
                .collect();
            Ok(SelectedWaitTargets {
                scope: BoardScope::Multi,
                machine_handle,
                targets,
            })
        }
    }
}

pub(super) fn initial_prepare_boards(
    ctx: &BoardContext,
    targets: Vec<WaitBoardTarget>,
    args: &WaitArgs,
    poll_ctx: &PollContext<'_>,
    emit_warning: &mut dyn FnMut(&Failure),
) -> Result<InitialPreparation, Failure> {
    let mut trackers: Vec<PollTracker> = vec![PollTracker::default(); targets.len()];
    let outcomes = {
        let mut items: Vec<(&str, &RegistryEntry, &mut PollTracker)> = targets
            .iter()
            .zip(trackers.iter_mut())
            .map(|(t, tr)| (t.alias.as_str(), &t.entry, tr))
            .collect();
        poll_boards_parallel(&mut items, poll_ctx)
    };

    let mut prepared = Vec::with_capacity(targets.len());
    let mut pending = Vec::new();
    let mut skipped = Vec::new();
    let mut first_err: Option<Failure> = None;
    let mut min_wake_hint: Option<Duration> = None;

    for ((target, tracker), outcome_res) in targets.into_iter().zip(trackers).zip(outcomes) {
        let outcome = match outcome_res {
            Ok(outcome) => outcome,
            Err(err) => {
                if is_fatal_limit_error(&err, poll_ctx.overall_deadline)
                    || poll_ctx.scope == BoardScope::Single
                {
                    return Err(err);
                }
                record_initial_skip(
                    &target.alias,
                    err,
                    &mut skipped,
                    &mut first_err,
                    emit_warning,
                );
                continue;
            }
        };
        let BoardPollOutcome::Loaded(loaded) = outcome else {
            if let BoardPollOutcome::Unavailable { warning, error } = outcome {
                if let Some(w) = warning {
                    emit_warning(&w);
                }
                skipped.push(SkippedBoard {
                    board: target.alias.clone(),
                    code: error.code,
                    message: redact_urls_in_text(&error.message),
                });
                if first_err.is_none() {
                    first_err = Some(error);
                }
                pending.push(PendingBoard { target, tracker });
            }
            continue;
        };
        match finish_prepared_board(ctx, target, tracker, *loaded, args, poll_ctx, emit_warning)? {
            PreparedSlot::Ready { board, wake_hint } => {
                if let Some(hint) = wake_hint {
                    min_wake_hint = Some(min_wake_hint.map_or(hint, |cur| cur.min(hint)));
                }
                prepared.push(*board);
            }
            PreparedSlot::Deferred { pending_board, err } => {
                record_initial_skip(
                    &pending_board.target.alias,
                    *err,
                    &mut skipped,
                    &mut first_err,
                    emit_warning,
                );
                pending.push(*pending_board);
            }
        }
    }

    if prepared.is_empty()
        && let Some(err) = first_err
    {
        return Err(err);
    }
    if prepared.is_empty() {
        return Err(Failure::new(
            Code::NotJoined,
            "no readable joined boards available to watch",
        ));
    }
    Ok(InitialPreparation {
        prepared,
        pending,
        skipped,
        next_wake_hint: min_wake_hint,
    })
}

enum PreparedSlot {
    Ready {
        board: Box<PreparedBoard>,
        wake_hint: Option<Duration>,
    },
    Deferred {
        pending_board: Box<PendingBoard>,
        err: Box<Failure>,
    },
}

fn finish_prepared_board(
    ctx: &BoardContext,
    target: WaitBoardTarget,
    mut tracker: PollTracker,
    loaded: super::poll::LoadedBoard,
    args: &WaitArgs,
    poll_ctx: &PollContext<'_>,
    emit_warning: &mut dyn FnMut(&Failure),
) -> Result<PreparedSlot, Failure> {
    for w in &loaded.warnings {
        emit_warning(w);
    }
    match derive_identity_with_deadline(
        ctx,
        target.entry.handle.as_deref(),
        target.machine_handle.as_deref(),
        loaded.binding.replica,
        args.as_handle.as_deref(),
        BoardIdentityMode::Read,
        poll_ctx.overall_deadline,
    ) {
        Ok(identity) => Ok(PreparedSlot::Ready {
            board: Box::new(PreparedBoard {
                target,
                binding: loaded.binding,
                projection: loaded.projection,
                caller: identity.caller,
                handle: identity.actor.name,
                project: identity.project,
                tracker,
                freshness: loaded.freshness,
            }),
            wake_hint: loaded.next_wake_hint,
        }),
        Err(err) => {
            if is_fatal_limit_error(&err, poll_ctx.overall_deadline)
                || poll_ctx.scope == BoardScope::Single
            {
                return Err(err);
            }
            tracker.record_backoff(poll_ctx.interval, BackoffKind::NonTransient);
            tracker.last_warned_code = Some(err.code);
            Ok(PreparedSlot::Deferred {
                pending_board: Box::new(PendingBoard { target, tracker }),
                err: Box::new(err),
            })
        }
    }
}

fn record_initial_skip(
    alias: &str,
    err: Failure,
    skipped: &mut Vec<SkippedBoard>,
    first_err: &mut Option<Failure>,
    emit_warning: &mut dyn FnMut(&Failure),
) {
    let message = redact_urls_in_text(&err.message);
    emit_warning(&Failure::new(
        err.code,
        format!("skipping board {alias}: {message}"),
    ));
    skipped.push(SkippedBoard {
        board: alias.to_owned(),
        code: err.code,
        message,
    });
    if first_err.is_none() {
        *first_err = Some(err);
    }
}

pub(super) struct ResolvedFilter {
    pub(super) filter: WaitFilter,
    pub(super) after_anchor: Option<EventId>,
    pub(super) anchor_projection: Option<BoardProjection>,
}

pub(super) fn resolve_wait_filter(
    detached: &beadroll_store::Settings,
    prepared: &mut [PreparedBoard],
    args: &WaitArgs,
    overall_deadline: Deadline,
) -> Result<ResolvedFilter, Failure> {
    let filter = match &args.target {
        WaitTarget::All => WaitFilter::All,
        WaitTarget::Inbox => WaitFilter::Inbox,
        WaitTarget::Channel(ch) => WaitFilter::Channel(ch.clone()),
        WaitTarget::Thread(raw) => {
            let Some(board) = prepared.first() else {
                return Err(Failure::new(Code::NotJoined, "no board selected"));
            };
            let uid = annotate_stale(
                resolve_thread_id_or_fail(&board.projection, &board.binding.prefix, raw),
                board.freshness,
                Code::ThreadNotFound,
            )?;
            WaitFilter::Thread {
                store_id: board.binding.store_id.clone(),
                generation: board.binding.generation.clone(),
                thread_uid: uid,
            }
        }
        WaitTarget::Auto(raw) => {
            let Some(board) = prepared.first() else {
                return Err(Failure::new(Code::NotJoined, "no board selected"));
            };
            match annotate_stale(
                resolve_auto_target(&board.projection, &board.binding.prefix, raw),
                board.freshness,
                Code::ThreadNotFound,
            )? {
                TargetMatch::Thread(uid) => WaitFilter::Thread {
                    store_id: board.binding.store_id.clone(),
                    generation: board.binding.generation.clone(),
                    thread_uid: uid,
                },
                TargetMatch::Channel(ch) => {
                    if args.after.is_some() {
                        return Err(Failure::new(
                            Code::Usage,
                            "--after requires a single thread target, not a channel",
                        ));
                    }
                    WaitFilter::Channel(ch)
                }
            }
        }
    };

    let (after_anchor, anchor_projection) = match (&args.after, &filter) {
        (Some(after_raw), WaitFilter::Thread { thread_uid, .. }) => {
            let Some(board) = prepared.first_mut() else {
                return Err(Failure::new(Code::NotJoined, "no board selected"));
            };
            let anchor_uid = resolve_after_message(board, *thread_uid, after_raw)?;
            let store =
                open_board_with_limits(detached, &board.target.entry, overall_deadline, None)?;
            let (binding, full_proj, anchor_proj) =
                load_board_snapshot_with_anchor_readonly(&store, anchor_uid)?;
            if !anchor_proj.ancestry().contains(anchor_uid) {
                return Err(Failure::new(
                    Code::MessageNotFound,
                    format!("message not found: {after_raw}"),
                ));
            }
            board.binding = binding;
            board.projection = Arc::new(full_proj);
            (Some(anchor_uid), Some(anchor_proj))
        }
        (Some(_), _) => {
            return Err(Failure::new(
                Code::Usage,
                "--after requires a single thread target",
            ));
        }
        (None, _) => (None, None),
    };

    Ok(ResolvedFilter {
        filter,
        after_anchor,
        anchor_projection,
    })
}

fn resolve_after_message(
    board: &PreparedBoard,
    thread_uid: EventId,
    raw: &str,
) -> Result<EventId, Failure> {
    let prefix = board.binding.prefix.as_str();
    let uid = annotate_stale(
        match board.projection.resolve_message_id(prefix, raw) {
            Ok(uid) => Ok(uid),
            Err(IdLookupError::NotFound) => Err(Failure::new(
                Code::MessageNotFound,
                format!("message not found: {raw}"),
            )),
            Err(IdLookupError::Ambiguous(uids)) => Err(ambiguous_message_failure(
                &board.projection,
                prefix,
                raw,
                &uids,
            )),
        },
        board.freshness,
        Code::MessageNotFound,
    )?;
    let belongs = board
        .projection
        .message(uid)
        .is_some_and(|msg| msg.thread_uid == thread_uid);
    if !belongs {
        let tid = board
            .projection
            .thread_short_id(prefix, thread_uid)
            .unwrap_or_else(|| thread_uid.to_string());
        return Err(Failure::new(
            Code::Validation,
            format!("message {raw} does not belong to thread {tid}"),
        ));
    }
    Ok(uid)
}

fn ambiguous_message_failure(
    projection: &BoardProjection,
    prefix: &str,
    raw: &str,
    uids: &[EventId],
) -> Failure {
    let candidates: Vec<Value> = uids
        .iter()
        .map(|&uid| {
            let id = projection
                .message_short_id(prefix, uid)
                .unwrap_or_else(|| uid.to_string());
            Fields::new()
                .with("id", id)
                .with("uid", uid.to_string())
                .into_value()
        })
        .collect();
    Failure::new(
        Code::AmbiguousId,
        format!("ambiguous message id {raw:?}; pass a longer prefix or full UUID"),
    )
    .with_details(
        Fields::new()
            .with("input", raw)
            .with("candidates", candidates)
            .into_value(),
    )
}

fn annotate_stale<T>(
    result: Result<T, Failure>,
    freshness: Freshness,
    target_code: Code,
) -> Result<T, Failure> {
    if !freshness.is_stale() {
        return result;
    }
    result.map_err(|mut err| {
        if err.code == target_code {
            err.message
                .push_str(" (local cache is stale; remote refresh failed)");
            err = err.with_hint(
                "local cache could not be refreshed; run `bead board sync` when the remote is reachable",
            );
        }
        err
    })
}

/// Derive a board-independent caller principal for `--cursor-file` header binding so per-board
/// handles, skipped boards, or joining/leaving boards never break multi-board cursor files while
/// each board entry still validates its exact per-board `caller_key`.
pub(super) fn compute_caller_binding(
    ctx: &BoardContext,
    as_handle: Option<&std::ffi::OsStr>,
    machine_handle: Option<&str>,
    overall_deadline: Deadline,
) -> Result<String, Failure> {
    let identity = derive_identity_with_deadline(
        ctx,
        None,
        machine_handle,
        ReplicaId::from_u32(0),
        as_handle,
        BoardIdentityMode::Read,
        overall_deadline,
    )?;
    Ok(identity.caller.key().to_owned())
}
