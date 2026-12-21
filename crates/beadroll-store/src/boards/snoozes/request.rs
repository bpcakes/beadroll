use std::collections::{BTreeMap, BTreeSet};

use beadroll_core::board::{
    ActionableTag, AwaitAnswerKind, AwaitOpKind, AwaitOpRecord, BoardChainId, BoardProjection,
    BoardThread, HandoffKind, RetractState, maximal_ids,
};
use beadroll_core::id::EventId;
use sha2::{Digest as _, Sha256};

use super::super::requests::{include_event, include_tag};

pub(super) struct RequestHistory<'a> {
    projection: &'a BoardProjection,
    thread: &'a BoardThread,
    changed_replies: Vec<&'a AwaitOpRecord>,
    mismatched: BTreeSet<EventId>,
}

type LiveChains = BTreeMap<BoardChainId, BTreeMap<u32, EventId>>;

impl<'a> RequestHistory<'a> {
    pub(super) fn new(projection: &'a BoardProjection, uid: EventId) -> Option<Self> {
        let thread = projection.thread(uid)?;
        if projection.root_retracted(uid) {
            return None;
        }
        let mut changed_replies: Vec<_> = thread
            .await_ops
            .iter()
            .filter(|op| {
                matches!(op.kind, AwaitOpKind::MessageAdd { .. })
                    && projection
                        .message(op.event_id)
                        .is_some_and(|msg| !msg.retract_heads.is_empty())
            })
            .collect();
        let mismatched = if changed_replies.is_empty() {
            BTreeSet::new()
        } else {
            let ids = projection.mismatched_answers(thread);
            changed_replies.retain(|op| !ids.contains(&op.event_id));
            ids
        };
        Some(Self {
            projection,
            thread,
            changed_replies,
            mismatched,
        })
    }

    pub(super) fn handles(&self) -> Vec<String> {
        self.thread.awaiting.actionable_handles()
    }

    pub(super) fn for_handle(&self, handle: &str) -> Option<String> {
        let tags = self.thread.awaiting.actionable_for(handle).tags;
        self.fingerprint(handle, &tags)
    }

    pub(super) fn fingerprint(&self, handle: &str, tags: &[ActionableTag]) -> Option<String> {
        if tags.is_empty() {
            return None;
        }
        let projection = self.projection;
        let thread = self.thread;
        let uid = thread.uid;
        let mut hash = Sha256::new();
        hash.update((handle.len() as u64).to_be_bytes());
        hash.update(handle);
        include_event(&mut hash, projection, b't', uid);
        for (&id, _) in &thread.status_heads {
            include_event(&mut hash, projection, b's', id);
        }
        for (&id, _) in &thread.kind_heads {
            include_event(&mut hash, projection, b'k', id);
        }
        let sources = tags
            .iter()
            .filter_map(|tag| tag.origin_msg)
            .filter(|&id| id != uid);
        for id in std::iter::once(uid)
            .chain(sources)
            .chain(self.reactivations(handle, tags))
        {
            if let Some(message) = projection.message(id) {
                for (&head, _) in &message.retract_heads {
                    include_event(&mut hash, projection, b'r', head);
                }
            }
        }
        for tag in tags {
            if tag.handoff == HandoffKind::Auto
                && let Some(id) = self.restored_return(handle, tag)
            {
                include_event(&mut hash, projection, b'r', id);
            }
            include_event(&mut hash, projection, b'a', tag.event_id);
            include_tag(&mut hash, tag);
        }
        Some(format!("{:x}", hash.finalize()))
    }

    // Undo can bring back exactly the same tag. Track only replies that
    // observed the tag and could remove it.
    fn reactivations(&self, handle: &str, tags: &[ActionableTag]) -> BTreeSet<EventId> {
        let ancestry = self.projection.ancestry();
        let mut changed = BTreeSet::new();
        for op in &self.changed_replies {
            let AwaitOpKind::MessageAdd {
                await_answer,
                await_clear,
                ..
            } = &op.kind
            else {
                continue;
            };
            let own = op.actor.name == handle;
            let removed = if await_clear.is_clear() {
                Some(AwaitAnswerKind::Both)
            } else if own {
                *await_answer
            } else {
                None
            };
            if let Some(removed) = removed
                && tags.iter().any(|tag| {
                    let affected = match tag.handoff {
                        HandoffKind::Explicit => removed.includes_explicit(),
                        HandoffKind::Auto => removed.includes_auto(),
                    };
                    affected && ancestry.reaches(op.event_id, tag.event_id)
                })
            {
                changed.insert(op.event_id);
            }
        }
        changed
    }

    // An answer returns to each requester once, even if it answered several asks.
    // Only losing the last supporting ask and gaining one back restarts that return.
    fn restored_return(&self, handle: &str, answer: &ActionableTag) -> Option<EventId> {
        let ancestry = self.projection.ancestry();
        let relevant = |op: &AwaitOpRecord| {
            !self.mismatched.contains(&op.event_id)
                && ancestry.reaches(answer.event_id, op.event_id)
                && (asks_for(op, handle, &answer.by) || removes_ask(op, &answer.by))
        };
        let changing: BTreeSet<_> = self
            .changed_replies
            .iter()
            .filter(|op| relevant(op))
            .map(|op| op.event_id)
            .collect();
        if changing.is_empty() {
            return None;
        }
        let mut asks = BTreeSet::new();
        let mut live = LiveChains::new();
        for op in self.thread.await_ops.iter().filter(|op| relevant(op)) {
            let node = ancestry.get(op.event_id)?;
            live.entry(node.chain)
                .or_default()
                .insert(node.pos, op.event_id);
            if asks_for(op, handle, &answer.by) {
                asks.insert(op.event_id);
            }
        }
        // A return survives if any maximal operation is an ask. Only the last
        // live operation on each causal chain can be maximal.
        let supported = |live: &LiveChains| {
            let tips = live
                .values()
                .filter_map(|chain| chain.last_key_value().map(|(_, &id)| id));
            maximal_ids(ancestry, tips)
                .iter()
                .any(|id| asks.contains(id))
        };
        let mut active = supported(&live);
        let mut restored = None;
        let mut registers = BTreeMap::<EventId, BTreeMap<EventId, RetractState>>::new();
        for change in &self.thread.retractions {
            let uid = change.message_uid;
            if !changing.contains(&uid) {
                continue;
            }
            let heads = registers.entry(uid).or_default();
            heads.retain(|&id, _| !ancestry.reaches(change.event_id, id));
            heads.insert(change.event_id, change.state);
            let node = ancestry.get(uid)?;
            let chain = live.get_mut(&node.chain)?;
            let changed = match heads.last_key_value() {
                Some((_, RetractState::Retracted)) => chain.remove(&node.pos).is_some(),
                _ => chain.insert(node.pos, uid).is_none(),
            };
            if changed {
                let next = supported(&live);
                if !active && next {
                    restored = Some(change.event_id);
                }
                active = next;
            }
        }
        restored
    }
}

fn asks_for(op: &AwaitOpRecord, requester: &str, recipient: &str) -> bool {
    op.actor.name == requester
        && op
            .kind
            .requested_handles()
            .iter()
            .any(|handle| handle == recipient)
}

fn removes_ask(op: &AwaitOpRecord, recipient: &str) -> bool {
    match &op.kind {
        AwaitOpKind::ThreadOpen { .. } => false,
        AwaitOpKind::ThreadClose => true,
        AwaitOpKind::ThreadAwait {
            await_clear,
            await_replace,
            ..
        } => {
            await_clear.is_clear()
                || await_replace
                    .as_ref()
                    .is_some_and(|keep| !keep.iter().any(|h| h == recipient))
        }
        AwaitOpKind::MessageAdd {
            await_clear,
            await_answer,
            ..
        } => {
            await_clear.is_clear()
                || (op.actor.name == recipient
                    && await_answer.is_some_and(|kind| kind.includes_explicit()))
        }
    }
}
