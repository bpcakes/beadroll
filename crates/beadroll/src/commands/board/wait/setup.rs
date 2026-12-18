use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use beadroll_core::board::{BoardCaller, BoardProjection, IdLookupError, TargetMatch};
use beadroll_core::code::Code;
use beadroll_core::id::EventId;
use beadroll_core::json::{Fields, Value};
use beadroll_store::{BoardBinding, BoardIdentityMode};

use super::cursor_codec::WaitFilter;
use super::poll::{BoardPollOutcome, PollContext, PollTracker, poll_one_board};
use crate::commands::Failure;
use crate::commands::board::read::{resolve_auto_target, resolve_thread_id_or_fail};
use crate::commands::board::{
    BoardContext, Freshness, SelectedBoard, SkippedBoard, WaitArgs, WaitTarget, derive_identity,
    record_skipped_board,
};

pub(super) struct PreparedBoard {
    pub(super) selected: SelectedBoard,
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
    pub(super) skipped: Vec<SkippedBoard>,
    pub(super) warnings: Vec<Failure>,
    pub(super) next_wake_hint: Option<Duration>,
}

pub(super) fn initial_prepare_boards(
    ctx: &BoardContext,
    selected_boards: Vec<SelectedBoard>,
    args: &WaitArgs,
    poll_ctx: &PollContext<'_>,
    mut skipped: Vec<SkippedBoard>,
    mut warnings: Vec<Failure>,
) -> Result<InitialPreparation, Failure> {
    let mut prepared = Vec::with_capacity(selected_boards.len());
    let mut first_err: Option<Failure> = None;
    let mut min_wake_hint: Option<Duration> = None;

    for selected in selected_boards {
        let mut tracker = PollTracker::default();
        let outcome = match poll_one_board(&selected, &mut tracker, poll_ctx) {
            Ok(outcome) => outcome,
            Err(err) => {
                record_skipped_board(
                    &selected.alias,
                    err,
                    poll_ctx.scope,
                    &mut skipped,
                    &mut warnings,
                    &mut first_err,
                )?;
                continue;
            }
        };
        let BoardPollOutcome::Loaded(loaded) = outcome else {
            if let BoardPollOutcome::Skipped { warning: Some(w) } = outcome {
                warnings.push(w);
            }
            continue;
        };
        let super::poll::LoadedBoard {
            binding,
            projection,
            freshness,
            warnings: board_warnings,
            next_wake_hint,
        } = *loaded;
        if let Some(hint) = next_wake_hint {
            min_wake_hint = Some(min_wake_hint.map_or(hint, |cur| cur.min(hint)));
        }
        warnings.extend(board_warnings);
        let identity = match derive_identity(
            ctx,
            &selected,
            binding.replica,
            args.as_handle.as_deref(),
            BoardIdentityMode::Read,
        ) {
            Ok(id) => id,
            Err(err) => {
                record_skipped_board(
                    &selected.alias,
                    err,
                    poll_ctx.scope,
                    &mut skipped,
                    &mut warnings,
                    &mut first_err,
                )?;
                continue;
            }
        };
        prepared.push(PreparedBoard {
            selected,
            binding,
            projection,
            caller: identity.caller,
            handle: identity.actor.name,
            project: identity.project,
            tracker,
            freshness,
        });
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
        skipped,
        warnings,
        next_wake_hint: min_wake_hint,
    })
}

pub(super) fn resolve_wait_filter(
    prepared: &[PreparedBoard],
    args: &WaitArgs,
) -> Result<(WaitFilter, Option<EventId>), Failure> {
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

    let after_anchor = match (&args.after, &filter) {
        (Some(after_raw), WaitFilter::Thread { thread_uid, .. }) => {
            let Some(board) = prepared.first() else {
                return Err(Failure::new(Code::NotJoined, "no board selected"));
            };
            Some(resolve_after_message(board, *thread_uid, after_raw)?)
        }
        (Some(_), _) => {
            return Err(Failure::new(
                Code::Usage,
                "--after requires a single thread target",
            ));
        }
        (None, _) => None,
    };

    Ok((filter, after_anchor))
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

pub(super) fn compute_caller_binding(prepared: &[PreparedBoard]) -> String {
    let distinct: BTreeSet<&str> = prepared.iter().map(|b| b.caller.key()).collect();
    if distinct.len() == 1
        && let Some(&only) = distinct.iter().next()
    {
        return only.to_owned();
    }
    let joined: Vec<&str> = distinct.into_iter().collect();
    format!("multi:{}", joined.join(","))
}
