use std::collections::{BTreeMap, BTreeSet};

use super::baseline::{ValidatedCoverage, head_refs_from_ids, maximal_ids, resolve_flaw_thread};
use super::inbox::{
    ChannelScope, Participation, ThreadAwaitingState, ThreadContext, caller_participated,
    classify_standalone_await_op,
};
use super::{
    BoardCaller, BoardCursor, DEFAULT_MAX_DEFERRED_PER_THREAD, DEFAULT_MAX_UNASSIGNED_UNKNOWN,
    HeadRef,
};
use crate::board::ancestry::{BoardAncestry, PlacedKind};
use crate::board::awaiting::AwaitOpKind;
use crate::board::digest::Digest128;
use crate::board::state::BoardProjection;
use crate::id::EventId;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeliveryCaps {
    pub max_deferred_per_thread: usize,
    pub max_unassigned_unknown: usize,
}

impl Default for DeliveryCaps {
    fn default() -> Self {
        Self {
            max_deferred_per_thread: DEFAULT_MAX_DEFERRED_PER_THREAD,
            max_unassigned_unknown: DEFAULT_MAX_UNASSIGNED_UNKNOWN,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ThreadDeliveryDelta {
    pub delivered_heads: Vec<HeadRef>,
    pub delivered_events: Vec<(EventId, Digest128)>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BoardInboxDelta {
    pub threads: BTreeMap<EventId, ThreadDeliveryDelta>,
}

impl BoardInboxDelta {
    pub fn is_empty(&self) -> bool {
        self.threads.is_empty()
    }
}

impl BoardCursor {
    pub fn apply_delivery_delta(
        &mut self,
        fresh_proj: &BoardProjection,
        caller: &BoardCaller,
        delta: &BoardInboxDelta,
        now_ms: u64,
    ) {
        self.apply_delivery_delta_with_caps(
            fresh_proj,
            caller,
            delta,
            now_ms,
            DeliveryCaps::default(),
        );
    }

    pub fn apply_delivery_delta_with_caps(
        &mut self,
        fresh_proj: &BoardProjection,
        caller: &BoardCaller,
        delta: &BoardInboxDelta,
        now_ms: u64,
        caps: DeliveryCaps,
    ) {
        let ancestry = fresh_proj.ancestry();
        self.last_used_ms = self.last_used_ms.max(now_ms);
        let pre = ValidatedCoverage::validate(self, ancestry);
        self.baseline_heads = head_refs_from_ids(ancestry, &pre.baseline);

        let flaws: Vec<(EventId, Option<EventId>)> = ancestry
            .placed_events()
            .filter_map(|(id, ev)| match ev.kind {
                PlacedKind::Flaw { target } => Some((id, target)),
                _ => None,
            })
            .collect();

        for (&thread_uid, tdelta) in &delta.threads {
            let surviving_delivered: Vec<EventId> = tdelta
                .delivered_heads
                .iter()
                .filter_map(|head| {
                    (ancestry.ancestry_digest(head.id) == Some(head.ancestry_digest))
                        .then_some(head.id)
                })
                .collect();
            let verified_delivered: BTreeSet<EventId> = tdelta
                .delivered_events
                .iter()
                .filter_map(|&(id, dig)| (ancestry.ancestry_digest(id) == Some(dig)).then_some(id))
                .collect();

            let tc = self.threads.entry(thread_uid).or_default();
            for &id in &verified_delivered {
                tc.deferred_retracted.remove(&id);
                tc.deferred_unknown.remove(&id);
                self.unassigned_unknown.remove(&id);
            }

            if surviving_delivered.is_empty() {
                continue;
            }

            let merged_ids = maximal_ids(
                ancestry,
                pre.thread_heads(thread_uid)
                    .iter()
                    .copied()
                    .chain(surviving_delivered.iter().copied()),
            );
            tc.heads = head_refs_from_ids(ancestry, &merged_ids);

            if let Some(thread) = fresh_proj.thread(thread_uid) {
                for &msg_uid in &thread.message_order {
                    if verified_delivered.contains(&msg_uid) {
                        continue;
                    }
                    if let Some(msg) = fresh_proj.message(msg_uid)
                        && msg.is_retracted()
                        && !caller.owns(&msg.actor)
                        && !pre.covers(ancestry, thread_uid, msg_uid)
                        && surviving_delivered
                            .iter()
                            .any(|&h| ancestry.reaches_or_eq(h, msg_uid))
                    {
                        tc.deferred_retracted.insert(msg_uid);
                    }
                }
            }

            for &(flaw_id, flaw_target) in &flaws {
                if verified_delivered.contains(&flaw_id)
                    || pre.covers(ancestry, thread_uid, flaw_id)
                    || !surviving_delivered
                        .iter()
                        .any(|&h| ancestry.reaches_or_eq(h, flaw_id))
                {
                    continue;
                }
                match resolve_flaw_thread(fresh_proj, flaw_target) {
                    Some(tid) if tid == thread_uid => {
                        tc.deferred_unknown.insert(flaw_id);
                    }
                    None => {
                        self.unassigned_unknown.insert(flaw_id);
                    }
                    Some(_) => {}
                }
            }
        }

        reclassify_upgraded_unknowns(self, fresh_proj, caller);
        enforce_caps(self, ancestry, caps);
    }
}

enum UpgradedAction {
    KeepInPlace,
    MoveToThreadUnknown(EventId),
    MoveToThreadRetracted(EventId),
    Prune,
}

fn classify_upgraded_id(
    fresh_proj: &BoardProjection,
    caller: &BoardCaller,
    event_id: EventId,
) -> UpgradedAction {
    let Some(node) = fresh_proj.ancestry().get(event_id) else {
        return UpgradedAction::KeepInPlace;
    };
    if matches!(node.kind, PlacedKind::Flaw { .. }) {
        return UpgradedAction::KeepInPlace;
    }
    if let Some(msg) = fresh_proj.message(event_id) {
        if caller.owns(&msg.actor) {
            return UpgradedAction::Prune;
        }
        if fresh_proj.root_retracted(msg.thread_uid) {
            return UpgradedAction::MoveToThreadUnknown(msg.thread_uid);
        }
        if msg.is_retracted() {
            return UpgradedAction::MoveToThreadRetracted(msg.thread_uid);
        }
        return UpgradedAction::MoveToThreadUnknown(msg.thread_uid);
    }
    for (&thread_uid, thread) in fresh_proj.threads() {
        let Some(op) = thread.await_ops.iter().find(|op| {
            op.event_id == event_id && matches!(op.kind, AwaitOpKind::ThreadAwait { .. })
        }) else {
            continue;
        };
        if caller.owns(&op.actor) {
            return UpgradedAction::Prune;
        }
        if fresh_proj.root_retracted(thread_uid) {
            return UpgradedAction::MoveToThreadUnknown(thread_uid);
        }
        let ctx = ThreadContext {
            awaiting: if thread
                .awaiting
                .actionable_for(caller.handle())
                .is_actionable()
            {
                ThreadAwaitingState::AwaitingCaller
            } else {
                ThreadAwaitingState::NotAwaitingCaller
            },
            participation: if caller_participated(fresh_proj, thread, caller) {
                Participation::Participated
            } else {
                Participation::Observer
            },
            channel_scope: ChannelScope::Other,
        };
        if classify_standalone_await_op(thread, op, caller, ctx).is_some() {
            return UpgradedAction::MoveToThreadUnknown(thread_uid);
        }
        return UpgradedAction::Prune;
    }
    UpgradedAction::Prune
}

fn reclassify_upgraded_unknowns(
    cursor: &mut BoardCursor,
    fresh_proj: &BoardProjection,
    caller: &BoardCaller,
) {
    let unassigned: Vec<EventId> = cursor.unassigned_unknown.iter().copied().collect();
    for id in unassigned {
        match classify_upgraded_id(fresh_proj, caller, id) {
            UpgradedAction::KeepInPlace => {}
            UpgradedAction::MoveToThreadUnknown(tid) => {
                cursor.unassigned_unknown.remove(&id);
                cursor
                    .threads
                    .entry(tid)
                    .or_default()
                    .deferred_unknown
                    .insert(id);
            }
            UpgradedAction::MoveToThreadRetracted(tid) => {
                cursor.unassigned_unknown.remove(&id);
                cursor
                    .threads
                    .entry(tid)
                    .or_default()
                    .deferred_retracted
                    .insert(id);
            }
            UpgradedAction::Prune => {
                cursor.unassigned_unknown.remove(&id);
            }
        }
    }

    let thread_uids: Vec<EventId> = cursor.threads.keys().copied().collect();
    for thread_uid in thread_uids {
        let unknowns: Vec<EventId> = cursor
            .threads
            .get(&thread_uid)
            .map(|tc| tc.deferred_unknown.iter().copied().collect())
            .unwrap_or_default();
        for id in unknowns {
            match classify_upgraded_id(fresh_proj, caller, id) {
                UpgradedAction::KeepInPlace => {}
                UpgradedAction::MoveToThreadUnknown(tid) => {
                    if tid != thread_uid {
                        if let Some(tc) = cursor.threads.get_mut(&thread_uid) {
                            tc.deferred_unknown.remove(&id);
                        }
                        cursor
                            .threads
                            .entry(tid)
                            .or_default()
                            .deferred_unknown
                            .insert(id);
                    }
                }
                UpgradedAction::MoveToThreadRetracted(tid) => {
                    if let Some(tc) = cursor.threads.get_mut(&thread_uid) {
                        tc.deferred_unknown.remove(&id);
                    }
                    cursor
                        .threads
                        .entry(tid)
                        .or_default()
                        .deferred_retracted
                        .insert(id);
                }
                UpgradedAction::Prune => {
                    if let Some(tc) = cursor.threads.get_mut(&thread_uid) {
                        tc.deferred_unknown.remove(&id);
                    }
                }
            }
        }
    }
}

pub(super) fn enforce_caps(cursor: &mut BoardCursor, ancestry: &BoardAncestry, caps: DeliveryCaps) {
    let mut strip_baseline_reaching: BTreeSet<EventId> = BTreeSet::new();
    for tc in cursor.threads.values_mut() {
        if tc.deferred_retracted.len() > caps.max_deferred_per_thread {
            let overflow = std::mem::take(&mut tc.deferred_retracted);
            tc.heads.clear();
            strip_baseline_reaching.extend(overflow);
        }
        if tc.deferred_unknown.len() > caps.max_deferred_per_thread {
            let overflow = std::mem::take(&mut tc.deferred_unknown);
            tc.heads.clear();
            strip_baseline_reaching.extend(overflow);
        }
    }
    if !strip_baseline_reaching.is_empty() {
        cursor.baseline_heads.retain(|head| {
            !strip_baseline_reaching
                .iter()
                .any(|&u| ancestry.reaches_or_eq(head.id, u))
        });
    }
    if cursor.unassigned_unknown.len() > caps.max_unassigned_unknown {
        cursor.unassigned_unknown.clear();
        cursor.baseline_heads.clear();
        for tc in cursor.threads.values_mut() {
            tc.heads.clear();
        }
    }
    cursor.threads.retain(|_, tc| !tc.is_empty());
}
