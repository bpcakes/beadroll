use std::collections::BTreeSet;

use beadroll_core::board::{
    ActorMeta, BOARD_MAX_DEPS, BOARD_MAX_REQUESTED_HANDLES, BoardCauses, BoardEvent, BoardOp,
    BoardProjection, ClearAwaiting, EncodeError, MessageAwaitDelta, ThreadAwaitDelta, ThreadStatus,
    encode_board_event, is_valid_board_handle,
};
use beadroll_core::id::{EventId, ReplicaId};

use super::checked_board_causes;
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

fn mint_unique_event_id(
    projection: &BoardProjection,
    checkpoint_set: &BTreeSet<EventId>,
    mint_id: &mut impl FnMut() -> EventId,
) -> Result<EventId, Error> {
    for _ in 0..64 {
        let id = mint_id();
        if !projection.ancestry().contains(id)
            && projection.pending().binary_search(&id).is_err()
            && !checkpoint_set.contains(&id)
        {
            return Ok(id);
        }
    }
    Err(Error::Validation(
        "could not mint a unique board event id after 64 attempts".to_owned(),
    ))
}

#[derive(Default)]
struct CheckpointAccumulator {
    checkpoints: Vec<EventId>,
    checkpoint_set: BTreeSet<EventId>,
    lines: Vec<Vec<u8>>,
}

fn push_checkpoint(
    projection: &BoardProjection,
    replica: ReplicaId,
    actor: &ActorMeta,
    cp_deps: Vec<EventId>,
    acc: &mut CheckpointAccumulator,
    mint_id: &mut impl FnMut() -> EventId,
) -> Result<EventId, Error> {
    let cp_id = mint_unique_event_id(projection, &acc.checkpoint_set, mint_id)?;
    let cp_event = BoardEvent {
        id: cp_id,
        replica,
        deps: cp_deps,
        actor: ActorMeta::named(&actor.name),
        op: BoardOp::Checkpoint,
    };
    let encoded = encode_board_event(&cp_event)
        .map_err(|err| Error::Validation(format!("cannot encode board checkpoint: {err}")))?;
    acc.checkpoints.push(cp_id);
    acc.checkpoint_set.insert(cp_id);
    acc.lines.push(encoded);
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
    mint_id: impl FnMut() -> EventId,
) -> Result<EncodedBoardBatch, Error> {
    let causes = checked_board_causes(projection, replica)?;
    build_with_causes(projection, replica, causes, actor, op, mint_id)
}

pub(super) fn build_with_causes(
    projection: &BoardProjection,
    replica: ReplicaId,
    causes: BoardCauses,
    actor: &ActorMeta,
    op: BoardOp,
    mut mint_id: impl FnMut() -> EventId,
) -> Result<EncodedBoardBatch, Error> {
    validate_op_targets(projection, &op)?;
    let mut remaining_frontier = causes.frontier;
    if let Some(pred) = causes.predecessor
        && let Ok(idx) = remaining_frontier.binary_search(&pred)
    {
        remaining_frontier.remove(idx);
    }

    let mut offset = 0usize;
    let mut current_pred = causes.predecessor;
    let mut acc = CheckpointAccumulator::default();

    while (remaining_frontier.len() - offset) + usize::from(current_pred.is_some()) > BOARD_MAX_DEPS
    {
        let take = if current_pred.is_some() {
            BOARD_MAX_DEPS - 1
        } else {
            BOARD_MAX_DEPS
        };
        let end = offset + take;
        let mut cp_deps = Vec::with_capacity(BOARD_MAX_DEPS);
        cp_deps.extend_from_slice(&remaining_frontier[offset..end]);
        offset = end;
        if let Some(pred) = current_pred {
            cp_deps.push(pred);
        }
        cp_deps.sort_unstable();
        cp_deps.dedup();

        let cp_id = push_checkpoint(projection, replica, actor, cp_deps, &mut acc, &mut mint_id)?;
        current_pred = Some(cp_id);
    }

    let mut final_deps = remaining_frontier[offset..].to_vec();
    if let Some(pred) = current_pred {
        final_deps.push(pred);
    }
    final_deps.sort_unstable();
    final_deps.dedup();

    let mut event = BoardEvent {
        id: mint_unique_event_id(projection, &acc.checkpoint_set, &mut mint_id)?,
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
                &mut acc,
                &mut mint_id,
            )?;
            event.deps = vec![cp_id];
            event.id = mint_unique_event_id(projection, &acc.checkpoint_set, &mut mint_id)?;
            encode_board_event(&event).map_err(|err| Error::Validation(err.to_string()))?
        }
        Err(err) => return Err(Error::Validation(err.to_string())),
    };
    acc.lines.push(encoded);

    Ok(EncodedBoardBatch {
        checkpoints: acc.checkpoints,
        event_id: event.id,
        lines: acc.lines,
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
