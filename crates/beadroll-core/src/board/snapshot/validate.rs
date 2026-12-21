use std::collections::{BTreeMap, BTreeSet};

use super::super::ancestry::{BoardAncestry, PlacedKind};
use super::super::awaiting::{AwaitOpKind, recompute_awaiting};
use super::super::event::ThreadStatus;
use super::super::state::{
    BoardMessage, BoardThread, KindHead, RegisterCandidates, finalize_register,
    record_register_candidate,
};
use crate::id::EventId;
use crate::projection::codec::Unreadable;

#[derive(Clone, Copy, PartialEq, Eq)]
enum AppliedRole {
    ThreadOpen(EventId),
    MessageAdd(EventId),
    ThreadStatus(EventId),
    ThreadAwait(EventId),
    MessageRetract(EventId),
}

fn bind_role(
    roles: &mut BTreeMap<EventId, AppliedRole>,
    id: EventId,
    role: AppliedRole,
) -> Result<(), Unreadable> {
    match roles.get(&id).copied() {
        Some(existing) if existing != role => Err(Unreadable("board op role conflict")),
        Some(_) => Ok(()),
        None => {
            roles.insert(id, role);
            Ok(())
        }
    }
}

pub(super) fn validate_thread_messages(
    ancestry: &BoardAncestry,
    threads: &BTreeMap<EventId, BoardThread>,
    messages: &BTreeMap<EventId, BoardMessage>,
) -> Result<(), Unreadable> {
    let mut referenced_messages = BTreeSet::new();
    let mut roles: BTreeMap<EventId, AppliedRole> = BTreeMap::new();

    for (&uid, msg) in messages {
        let role = if msg.is_root() {
            AppliedRole::ThreadOpen(uid)
        } else {
            AppliedRole::MessageAdd(msg.thread_uid)
        };
        bind_role(&mut roles, uid, role)?;
        for (&head_id, _) in &msg.retract_heads {
            bind_role(&mut roles, head_id, AppliedRole::MessageRetract(uid))?;
        }
    }

    for (&uid, thread) in threads {
        let Some(root_msg) = messages.get(&uid) else {
            return Err(Unreadable("board thread root missing"));
        };
        for &msg_uid in &thread.message_order {
            if !referenced_messages.insert(msg_uid) {
                return Err(Unreadable("duplicate board thread message"));
            }
            let Some(msg) = messages.get(&msg_uid) else {
                return Err(Unreadable("board thread message missing"));
            };
            if msg.thread_uid != uid {
                return Err(Unreadable("board thread message mismatch"));
            }
        }
        if !thread.had_branch {
            let linear = thread
                .message_order
                .windows(2)
                .all(|pair| matches!(pair, [prev, next] if ancestry.reaches(*next, *prev)));
            if !linear {
                return Err(Unreadable("board linear message order"));
            }
        } else if ancestry.poset_order(&thread.message_order) != thread.message_order {
            return Err(Unreadable("board branched message order"));
        }

        validate_thread_roles(uid, thread, root_msg, messages, ancestry, &mut roles)?;
        let retracted: BTreeSet<EventId> = thread
            .message_order
            .iter()
            .copied()
            .filter(|id| messages.get(id).is_some_and(BoardMessage::is_retracted))
            .collect();
        if recompute_awaiting(&thread.await_ops, &retracted, ancestry) != thread.awaiting {
            return Err(Unreadable("board awaiting mismatch"));
        }
    }
    if referenced_messages.len() != messages.len() {
        return Err(Unreadable("orphan board message"));
    }
    for msg in messages.values() {
        if let Some(reply_to) = msg.reply_to {
            let valid = reply_to != msg.uid
                && messages
                    .get(&reply_to)
                    .is_some_and(|parent| parent.thread_uid == msg.thread_uid)
                && ancestry.reaches(msg.uid, reply_to);
            if !valid {
                return Err(Unreadable("board reply_to mismatch"));
            }
        }
    }
    // Every Applied event with no Applied descendant (even under inert checkpoints/flaws)
    // cannot be dominated in any register and must appear in a concrete state role.
    let total = ancestry.events.len();
    let mut reaches_applied_desc = vec![false; total];
    for (idx, (&id, node)) in ancestry.events.iter().enumerate().rev() {
        let is_applied = node.kind == PlacedKind::Applied;
        if is_applied && !reaches_applied_desc[idx] && !roles.contains_key(&id) {
            return Err(Unreadable("board unrepresented applied frontier event"));
        }
        if is_applied || reaches_applied_desc[idx] {
            for dep in &node.deps {
                if let Some(dep_idx) = ancestry.events.get_index_of(dep) {
                    reaches_applied_desc[dep_idx] = true;
                }
            }
        }
    }
    validate_retractions(ancestry, threads, messages, &mut roles)
}

fn validate_retractions(
    ancestry: &BoardAncestry,
    threads: &BTreeMap<EventId, BoardThread>,
    messages: &BTreeMap<EventId, BoardMessage>,
    roles: &mut BTreeMap<EventId, AppliedRole>,
) -> Result<(), Unreadable> {
    let mut candidates = BTreeMap::new();
    for thread in threads.values() {
        if thread.reordered_retraction_ids(ancestry).is_some() {
            return Err(Unreadable("board retraction order"));
        }
        for op in &thread.retractions {
            if messages
                .get(&op.message_uid)
                .is_none_or(|msg| msg.thread_uid != thread.uid || msg.retract_heads.is_empty())
            {
                return Err(Unreadable("board retraction target"));
            }
            bind_role(
                roles,
                op.event_id,
                AppliedRole::MessageRetract(op.message_uid),
            )?;
            record_register_candidate(
                candidates.entry(op.message_uid).or_default(),
                op.event_id,
                op.state,
                ancestry,
            );
        }
    }
    for (&uid, msg) in messages {
        if msg.retract_heads.is_empty() {
            continue;
        }
        let history = candidates.remove(&uid).unwrap_or_default();
        let heads = finalize_register(history, ancestry);
        if !heads
            .iter()
            .map(|(&id, &state)| (id, state))
            .eq(msg.retract_heads.iter().map(|(&id, head)| (id, head.state)))
        {
            return Err(Unreadable("board retraction heads mismatch"));
        }
    }
    Ok(())
}

fn validate_thread_roles(
    uid: EventId,
    thread: &BoardThread,
    root_msg: &BoardMessage,
    messages: &BTreeMap<EventId, BoardMessage>,
    ancestry: &BoardAncestry,
    roles: &mut BTreeMap<EventId, AppliedRole>,
) -> Result<(), Unreadable> {
    let mut close_ops: BTreeMap<EventId, &str> = BTreeMap::new();
    let mut kind_candidates: RegisterCandidates<KindHead> = BTreeMap::new();
    for op in &thread.await_ops {
        match &op.kind {
            AwaitOpKind::ThreadOpen { .. } => {
                bind_role(roles, op.event_id, AppliedRole::ThreadOpen(uid))?;
                if op.actor != root_msg.actor {
                    return Err(Unreadable("board thread_open actor mismatch"));
                }
            }
            AwaitOpKind::MessageAdd { .. } => {
                bind_role(roles, op.event_id, AppliedRole::MessageAdd(uid))?;
                let Some(msg) = messages.get(&op.event_id) else {
                    return Err(Unreadable("board await op message missing"));
                };
                if msg.thread_uid != uid || msg.is_root() || op.actor != msg.actor {
                    return Err(Unreadable("board await op message mismatch"));
                }
            }
            AwaitOpKind::ThreadAwait { kind, .. } => {
                bind_role(roles, op.event_id, AppliedRole::ThreadAwait(uid))?;
                if let Some(kind_name) = kind {
                    record_register_candidate(
                        &mut kind_candidates,
                        op.event_id,
                        KindHead {
                            kind: kind_name.clone(),
                            by: op.actor.name.clone(),
                            at_ms: op.at_ms,
                        },
                        ancestry,
                    );
                }
            }
            AwaitOpKind::ThreadClose => {
                bind_role(roles, op.event_id, AppliedRole::ThreadStatus(uid))?;
                close_ops.insert(op.event_id, op.actor.name.as_str());
            }
        }
    }

    validate_status_heads(uid, thread, root_msg, &close_ops, ancestry, roles)?;
    validate_kind_heads(uid, thread, root_msg, kind_candidates, ancestry, roles)?;
    Ok(())
}

fn validate_status_heads(
    uid: EventId,
    thread: &BoardThread,
    root_msg: &BoardMessage,
    close_ops: &BTreeMap<EventId, &str>,
    ancestry: &BoardAncestry,
    roles: &mut BTreeMap<EventId, AppliedRole>,
) -> Result<(), Unreadable> {
    for (&head_id, head) in &thread.status_heads {
        if head_id == uid {
            bind_role(roles, head_id, AppliedRole::ThreadOpen(uid))?;
            if head.status != ThreadStatus::Open
                || head.reason.is_some()
                || head.by != root_msg.actor.name
            {
                return Err(Unreadable("board root status mismatch"));
            }
            continue;
        }
        bind_role(roles, head_id, AppliedRole::ThreadStatus(uid))?;
        if head.status.clears_awaiting() {
            if close_ops.get(&head_id).copied() != Some(head.by.as_str()) {
                return Err(Unreadable("board close status mismatch"));
            }
        } else if close_ops.contains_key(&head_id) {
            return Err(Unreadable("board open status close conflict"));
        }
    }

    if close_ops.is_empty() {
        return Ok(());
    }
    let cover = (thread.status_heads.len() > 8)
        .then(|| ancestry.strict_past_clock(thread.status_heads.iter().map(|(&id, _)| id)));
    for &close_id in close_ops.keys() {
        if thread.status_heads.contains_key(&close_id) {
            continue;
        }
        let covered = match &cover {
            Some(clock) => ancestry
                .get(close_id)
                .is_some_and(|node| clock.reaches_node(ancestry, node)),
            None => thread
                .status_heads
                .iter()
                .any(|(&head_id, _)| ancestry.reaches(head_id, close_id)),
        };
        if !covered {
            return Err(Unreadable("board close status uncovered"));
        }
    }
    Ok(())
}

fn validate_kind_heads(
    uid: EventId,
    thread: &BoardThread,
    root_msg: &BoardMessage,
    kind_candidates: RegisterCandidates<KindHead>,
    ancestry: &BoardAncestry,
    roles: &mut BTreeMap<EventId, AppliedRole>,
) -> Result<(), Unreadable> {
    for (&head_id, _) in &thread.kind_heads {
        let role = if head_id == uid {
            AppliedRole::ThreadOpen(uid)
        } else {
            AppliedRole::ThreadAwait(uid)
        };
        bind_role(roles, head_id, role)?;
    }
    if kind_candidates.is_empty() {
        let Some((&head_id, root_head)) = thread.kind_heads.iter().next() else {
            return Err(Unreadable("board root kind missing"));
        };
        if thread.kind_heads.len() != 1
            || head_id != uid
            || root_head.by != root_msg.actor.name
            || root_head.kind != thread.opening_kind
        {
            return Err(Unreadable("board root kind mismatch"));
        }
    } else if finalize_register(kind_candidates, ancestry) != thread.kind_heads {
        return Err(Unreadable("board kind heads mismatch"));
    }
    Ok(())
}
