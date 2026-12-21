use std::collections::{BTreeMap, BTreeSet};

use beadroll_core::board::{
    ActionableTag, AwaitAnswerKind, AwaitOpKind, AwaitOpRecord, BoardProjection, BoardThread,
    HandoffKind, maximal_ids,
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
            include_event(&mut hash, projection, b'a', tag.event_id);
            include_tag(&mut hash, tag);
        }
        Some(format!("{:x}", hash.finalize()))
    }

    // Undo can bring back exactly the same tag. Track only replies that
    // observed and removed it, or supplied the ask behind an automatic return.
    fn reactivations(&self, handle: &str, tags: &[ActionableTag]) -> BTreeSet<EventId> {
        let ancestry = self.projection.ancestry();
        let mut changed = BTreeSet::new();
        let mut asks = BTreeMap::<&str, Vec<EventId>>::new();
        for op in &self.changed_replies {
            let AwaitOpKind::MessageAdd {
                await_answer,
                await_clear,
                await_add,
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
            // Only a live ask can sustain a return, even if this reply also removed a tag.
            if own && !await_add.is_empty() && self.live_reply(op.event_id) {
                for recipient in await_add {
                    asks.entry(recipient).or_default().push(op.event_id);
                }
            }
        }
        if asks.is_empty() {
            return changed;
        }
        for tag in tags.iter().filter(|tag| tag.handoff == HandoffKind::Auto) {
            let Some(candidates) = asks.get(tag.by.as_str()) else {
                continue;
            };
            let mut removals = None;
            for &ask in candidates {
                if changed.contains(&ask) || !ancestry.reaches(tag.event_id, ask) {
                    continue;
                }
                let prior = removals.get_or_insert_with(|| self.prior_removals(tag));
                if !prior.iter().any(|&id| ancestry.reaches(id, ask)) {
                    changed.insert(ask);
                }
            }
        }
        changed
    }

    fn live_reply(&self, id: EventId) -> bool {
        self.projection
            .message(id)
            .is_some_and(|msg| !msg.is_retracted())
    }

    // A reply only returns an ask it observed before any other live answer,
    // clear or replacement retired that ask. Concurrent removals do not count.
    fn prior_removals(&self, answer: &ActionableTag) -> Vec<EventId> {
        let ancestry = self.projection.ancestry();
        maximal_ids(
            ancestry,
            self.thread.await_ops.iter().filter_map(|op| {
                if self.mismatched.contains(&op.event_id)
                    || !ancestry.reaches(answer.event_id, op.event_id)
                {
                    return None;
                }
                let removes = match &op.kind {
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
                                .is_some_and(|keep| !keep.contains(&answer.by))
                    }
                    AwaitOpKind::MessageAdd {
                        await_clear,
                        await_answer,
                        ..
                    } => {
                        (await_clear.is_clear()
                            || (op.actor.name == answer.by
                                && await_answer.is_some_and(|kind| kind.includes_explicit())))
                            && self.live_reply(op.event_id)
                    }
                };
                removes.then_some(op.event_id)
            }),
        )
    }
}
