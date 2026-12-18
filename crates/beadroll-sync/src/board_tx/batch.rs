use std::collections::BTreeSet;

use beadroll_core::board::{
    ActorMeta, BOARD_MAX_DEPS, BOARD_MAX_REQUESTED_HANDLES, BoardEvent, BoardOp, BoardProjection,
    ClearAwaiting, EncodeError, MessageAwaitDelta, ThreadAwaitDelta, ThreadStatus,
    encode_board_event, is_valid_board_handle,
};
use beadroll_core::id::{EventId, ReplicaId};

use super::check_own_board_chain;
use crate::error::Error;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EncodedBoardBatch {
    pub checkpoints: Vec<EventId>,
    pub event_id: EventId,
    pub lines: Vec<Vec<u8>>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ReplyAwaitMode {
    #[default]
    Default,
    KeepAwaiting,
    ClearAwaiting,
}

fn full_deps_len(frontier: &[EventId], pred: Option<EventId>) -> usize {
    match pred {
        Some(p) if frontier.binary_search(&p).is_err() => frontier.len() + 1,
        _ => frontier.len(),
    }
}

fn mint_unique_event_id(
    projection: &BoardProjection,
    checkpoints: &[EventId],
    mint_id: &mut impl FnMut() -> EventId,
) -> Result<EventId, Error> {
    for _ in 0..64 {
        let id = mint_id();
        if !projection.ancestry().contains(id)
            && projection.pending().binary_search(&id).is_err()
            && !checkpoints.contains(&id)
        {
            return Ok(id);
        }
    }
    Err(Error::Validation(
        "could not mint a unique board event id after 64 attempts".to_owned(),
    ))
}

fn push_checkpoint(
    projection: &BoardProjection,
    replica: ReplicaId,
    actor: &ActorMeta,
    cp_deps: Vec<EventId>,
    checkpoints: &mut Vec<EventId>,
    lines: &mut Vec<Vec<u8>>,
    mint_id: &mut impl FnMut() -> EventId,
) -> Result<EventId, Error> {
    let cp_id = mint_unique_event_id(projection, checkpoints, mint_id)?;
    let cp_event = BoardEvent {
        id: cp_id,
        replica,
        deps: cp_deps,
        actor: actor.clone(),
        op: BoardOp::Checkpoint,
    };
    let encoded = encode_board_event(&cp_event)
        .map_err(|err| Error::Validation(format!("cannot encode board checkpoint: {err}")))?;
    checkpoints.push(cp_id);
    lines.push(encoded);
    Ok(cp_id)
}

fn validate_op_targets(projection: &BoardProjection, op: &BoardOp) -> Result<(), Error> {
    match op {
        BoardOp::ThreadOpen { .. } | BoardOp::Checkpoint => Ok(()),
        BoardOp::MessageAdd {
            thread_uid,
            reply_to,
            ..
        } => {
            if projection.thread(*thread_uid).is_none() {
                return Err(Error::Validation(format!(
                    "board thread {thread_uid} does not exist"
                )));
            }
            if let Some(rt) = reply_to
                && !projection
                    .message(*rt)
                    .is_some_and(|m| m.thread_uid == *thread_uid)
            {
                return Err(Error::Validation(format!(
                    "reply target {rt} does not belong to board thread {thread_uid}"
                )));
            }
            Ok(())
        }
        BoardOp::ThreadStatus { thread_uid, .. } | BoardOp::ThreadAwait { thread_uid, .. } => {
            if projection.thread(*thread_uid).is_none() {
                return Err(Error::Validation(format!(
                    "board thread {thread_uid} does not exist"
                )));
            }
            Ok(())
        }
        BoardOp::MessageRetract { message_uid, .. } => {
            if projection.message(*message_uid).is_none() {
                return Err(Error::Validation(format!(
                    "board message {message_uid} does not exist"
                )));
            }
            Ok(())
        }
    }
}

/// Build and pre-validate a Format 2 event batch in memory, emitting automatic inert `checkpoint`
/// events whenever `(placed_frontier ∪ own_predecessor).len() > 1,024`, preserving own-predecessor
/// linkage and enforcing the 262,144-byte encoded line limit before touching disk.
pub fn build_board_event_batch(
    projection: &BoardProjection,
    replica: ReplicaId,
    actor: &ActorMeta,
    op: BoardOp,
    mut mint_id: impl FnMut() -> EventId,
) -> Result<EncodedBoardBatch, Error> {
    check_own_board_chain(projection, replica)?;
    validate_op_targets(projection, &op)?;
    let causes = projection.causes_for(replica);

    let mut remaining_frontier = causes.frontier;
    remaining_frontier.sort_unstable();
    remaining_frontier.dedup();

    let mut current_pred = causes.predecessor;
    let mut checkpoints = Vec::new();
    let mut lines = Vec::new();

    while full_deps_len(&remaining_frontier, current_pred) > BOARD_MAX_DEPS {
        let mut cp_deps = Vec::with_capacity(BOARD_MAX_DEPS);
        if let Some(pred) = current_pred {
            if let Ok(idx) = remaining_frontier.binary_search(&pred) {
                remaining_frontier.remove(idx);
            }
            cp_deps.push(pred);
            let take = BOARD_MAX_DEPS - 1;
            cp_deps.extend(remaining_frontier.drain(..take));
        } else {
            cp_deps.extend(remaining_frontier.drain(..BOARD_MAX_DEPS));
        }
        cp_deps.sort_unstable();
        cp_deps.dedup();

        let cp_id = push_checkpoint(
            projection,
            replica,
            actor,
            cp_deps,
            &mut checkpoints,
            &mut lines,
            &mut mint_id,
        )?;
        current_pred = Some(cp_id);

        let pos = remaining_frontier.partition_point(|&id| id < cp_id);
        remaining_frontier.insert(pos, cp_id);
    }

    let mut final_deps = remaining_frontier;
    if let Some(pred) = current_pred
        && final_deps.binary_search(&pred).is_err()
    {
        final_deps.push(pred);
    }
    final_deps.sort_unstable();
    final_deps.dedup();

    let mut event = BoardEvent {
        id: mint_unique_event_id(projection, &checkpoints, &mut mint_id)?,
        replica,
        deps: final_deps,
        actor: actor.clone(),
        op,
    };
    let encoded = match encode_board_event(&event) {
        Ok(bytes) => bytes,
        Err(EncodeError::LineTooLarge { .. }) if event.deps.len() > 1 => {
            let compact_deps = std::mem::take(&mut event.deps);
            let cp_id = push_checkpoint(
                projection,
                replica,
                actor,
                compact_deps,
                &mut checkpoints,
                &mut lines,
                &mut mint_id,
            )?;
            event.deps = vec![cp_id];
            event.id = mint_unique_event_id(projection, &checkpoints, &mut mint_id)?;
            encode_board_event(&event).map_err(|err| Error::Validation(err.to_string()))?
        }
        Err(err) => return Err(Error::Validation(err.to_string())),
    };
    lines.push(encoded);

    Ok(EncodedBoardBatch {
        checkpoints,
        event_id: event.id,
        lines,
    })
}

fn ensure_active_thread(
    projection: &BoardProjection,
    thread_uid: EventId,
) -> Result<&beadroll_core::board::BoardThread, Error> {
    let Some(thread) = projection.thread(thread_uid) else {
        return Err(Error::Validation(format!(
            "board thread {thread_uid} not found"
        )));
    };
    if projection.root_retracted(thread_uid) {
        return Err(Error::Validation(format!(
            "board thread {thread_uid} has a retracted root message; undo retraction first"
        )));
    }
    Ok(thread)
}

fn validate_requested_handles(handles: &[String]) -> Result<Vec<String>, Error> {
    let mut unique = BTreeSet::new();
    for handle in handles {
        if !is_valid_board_handle(handle) {
            return Err(Error::Validation(format!(
                "invalid board handle {handle:?}"
            )));
        }
        unique.insert(handle.clone());
    }
    if unique.len() > BOARD_MAX_REQUESTED_HANDLES {
        return Err(Error::Validation(format!(
            "requested {} handles, maximum is {BOARD_MAX_REQUESTED_HANDLES}",
            unique.len()
        )));
    }
    Ok(unique.into_iter().collect())
}

pub fn plan_reply_await_delta(
    projection: &BoardProjection,
    thread_uid: EventId,
    caller_handle: &str,
    mode: ReplyAwaitMode,
    extra_ask: &[String],
) -> Result<MessageAwaitDelta, Error> {
    let _ = ensure_active_thread(projection, thread_uid)?;
    let await_add = validate_requested_handles(extra_ask)?;
    match mode {
        ReplyAwaitMode::ClearAwaiting => Ok(MessageAwaitDelta {
            await_answer: None,
            await_add,
            await_clear: ClearAwaiting::Clear,
        }),
        ReplyAwaitMode::KeepAwaiting => Ok(MessageAwaitDelta {
            await_answer: None,
            await_add,
            await_clear: ClearAwaiting::Keep,
        }),
        ReplyAwaitMode::Default => {
            let actionable = projection.actionable_for(thread_uid, caller_handle);
            Ok(MessageAwaitDelta {
                await_answer: actionable.answer_kind,
                await_add,
                await_clear: ClearAwaiting::Keep,
            })
        }
    }
}

pub fn plan_ask_await_delta(
    projection: &BoardProjection,
    thread_uid: EventId,
    caller_handle: &str,
    requested: &[String],
) -> Result<ThreadAwaitDelta, Error> {
    let thread = ensure_active_thread(projection, thread_uid)?;
    let handles = validate_requested_handles(requested)?;
    if handles.is_empty() {
        return Err(Error::Validation(
            "ask requires at least one handle or --clear".to_owned(),
        ));
    }

    let mut keep = Vec::new();
    let mut add = Vec::new();
    for handle in handles {
        match thread.awaiting.explicit.get(&handle) {
            Some(tags) if tags.values().any(|tag| tag.by != caller_handle) => {
                keep.push(handle.clone());
                if !tags.values().any(|tag| tag.by == caller_handle) {
                    add.push(handle);
                }
            }
            _ => {
                add.push(handle);
            }
        }
    }

    Ok(ThreadAwaitDelta {
        await_replace: Some(keep),
        await_add: add,
        await_clear: ClearAwaiting::Keep,
        kind: None,
    })
}

pub fn plan_thread_status(
    projection: &BoardProjection,
    thread_uid: EventId,
    target_status: ThreadStatus,
    reason: Option<String>,
) -> Result<Option<BoardOp>, Error> {
    let thread = ensure_active_thread(projection, thread_uid)?;
    let already_settled = match target_status {
        ThreadStatus::Open => thread.status() == ThreadStatus::Open,
        ThreadStatus::Resolved | ThreadStatus::Archived => {
            thread.status() == target_status && thread.awaiting.is_empty()
        }
    };
    if already_settled {
        return Ok(None);
    }
    Ok(Some(BoardOp::ThreadStatus {
        thread_uid,
        status: target_status,
        reason,
    }))
}
