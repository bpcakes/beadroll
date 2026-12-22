use std::collections::{BTreeMap, BTreeSet};

use beadroll_core::board::{
    ActionableTag, AwaitAnswerKind, AwaitOpKind, AwaitOpRecord, BoardAncestry, BoardChainId,
    BoardProjection, BoardThread, HandoffKind, RetractState, maximal_ids,
};
use beadroll_core::id::EventId;
use sha2::{Digest as _, Sha256};

use super::super::requests::{include_event, include_tag};

pub(super) struct RequestHistory<'a> {
    projection: &'a BoardProjection,
    thread: &'a BoardThread,
    changed_replies: Vec<&'a AwaitOpRecord>,
    mismatched: BTreeSet<EventId>,
    changes: Vec<(EventId, RetractState)>,
    change_counts: BTreeMap<EventId, u64>,
}

type LiveChains = BTreeMap<BoardChainId, BTreeMap<u32, EventId>>;

// Concurrent restores can have different IDs on each replica while describing
// the same transition. Only actual changes to the winning state affect a snooze.
fn visibility_changes(
    thread: &BoardThread,
    ancestry: &BoardAncestry,
) -> Vec<(EventId, RetractState)> {
    let mut registers = BTreeMap::<EventId, BTreeMap<EventId, RetractState>>::new();
    let mut changes = Vec::new();
    for change in &thread.retractions {
        let heads = registers.entry(change.message_uid).or_default();
        let before = heads
            .last_key_value()
            .map_or(RetractState::Active, |(_, &state)| state);
        heads.retain(|&id, _| !ancestry.reaches(change.event_id, id));
        heads.insert(change.event_id, change.state);
        if let Some((_, &after)) = heads.last_key_value()
            && before != after
        {
            changes.push((change.message_uid, after));
        }
    }
    changes
}

impl<'a> RequestHistory<'a> {
    pub(super) fn new(projection: &'a BoardProjection, uid: EventId) -> Option<Self> {
        let thread = projection.thread(uid)?;
        if projection.root_retracted(uid) {
            return None;
        }
        let changes = visibility_changes(thread, projection.ancestry());
        let mut change_counts = BTreeMap::new();
        for &(uid, _) in &changes {
            *change_counts.entry(uid).or_default() += 1;
        }
        let mut changed_replies: Vec<_> = thread
            .await_ops
            .iter()
            .filter(|op| {
                matches!(op.kind, AwaitOpKind::MessageAdd { .. })
                    && change_counts.contains_key(&op.event_id)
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
            changes,
            change_counts,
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
            if let Some(count) = self.change_counts.get(&id) {
                include_event(&mut hash, projection, b'r', id);
                hash.update(count.to_be_bytes());
            }
        }
        for tag in tags {
            if tag.handoff == HandoffKind::Auto
                && let Some(count) = self.return_restorations(handle, tag)
            {
                hash.update(b"w");
                hash.update(count.to_be_bytes());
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
            if let Some(removed) = message_removal(op, handle)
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
    fn return_restorations(&self, handle: &str, answer: &ActionableTag) -> Option<u64> {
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
        let mut restored = 0;
        for &(uid, state) in &self.changes {
            if !changing.contains(&uid) {
                continue;
            }
            let node = ancestry.get(uid)?;
            let chain = live.get_mut(&node.chain)?;
            if state.is_retracted() {
                chain.remove(&node.pos);
            } else {
                chain.insert(node.pos, uid);
            }
            let next = supported(&live);
            if !active && next {
                restored += 1;
            }
            active = next;
        }
        (restored != 0).then_some(restored)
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
    op.kind.permanently_removes_ask_for(recipient)
        || message_removal(op, recipient).is_some_and(AwaitAnswerKind::includes_explicit)
}

fn message_removal(op: &AwaitOpRecord, recipient: &str) -> Option<AwaitAnswerKind> {
    let AwaitOpKind::MessageAdd {
        await_clear,
        await_answer,
        ..
    } = &op.kind
    else {
        return None;
    };
    if await_clear.is_clear() {
        Some(AwaitAnswerKind::Both)
    } else if op.actor.name == recipient {
        *await_answer
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::id_at;
    use beadroll_core::board::{ActorMeta, ClearAwaiting};

    #[test]
    fn message_clears_and_answers_can_interrupt_a_return_without_retiring_the_ask() {
        let reply = |await_clear, await_answer| AwaitOpRecord {
            event_id: id_at(100, 1),
            actor: ActorMeta::named("bob"),
            at_ms: 100,
            kind: AwaitOpKind::MessageAdd {
                await_add: vec![],
                await_clear,
                await_answer,
            },
        };
        let clear = reply(ClearAwaiting::Clear, None);
        let answer = reply(ClearAwaiting::Keep, Some(AwaitAnswerKind::Explicit));
        let ack = reply(ClearAwaiting::Keep, Some(AwaitAnswerKind::Auto));
        assert!(removes_ask(&clear, "alice"));
        assert!(!clear.kind.permanently_removes_ask_for("alice"));
        assert!(removes_ask(&answer, "bob"));
        assert!(!answer.kind.permanently_removes_ask_for("bob"));
        assert!(!removes_ask(&answer, "alice"));
        assert!(!removes_ask(&ack, "bob"));
    }
}
