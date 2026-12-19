use std::collections::{BTreeMap, BTreeSet};

use super::baseline::{
    ValidatedCoverage, digest_thread_flaws, digest_thread_retracted, digest_unassigned_flaws,
    head_refs_from_ids, resolve_flaw_thread,
};
use super::inbox::classify_standalone_await_tag;
use super::{
    BoardCaller, BoardCursor, DEFAULT_MAX_DEFERRED_PER_THREAD, DEFAULT_MAX_UNASSIGNED_UNKNOWN,
    ThreadContext,
};
use crate::board::ancestry::{PlacedKind, maximal_ids};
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
        let pre = ValidatedCoverage::validate_with_projection(self, fresh_proj);
        self.baseline_heads = head_refs_from_ids(ancestry, &pre.baseline);
        clear_invalidated_overflows(self, &pre);

        // Normalize every existing thread's heads to its validated coverage BEFORE removing
        // cross-thread deferred exceptions, so a temporarily invalid head in another thread can
        // never survive and later resurrect to swallow an event whose exception was removed.
        for (&tid, tc) in &mut self.threads {
            tc.heads = head_refs_from_ids(ancestry, pre.thread_heads(tid));
            if tc.heads.is_empty() {
                tc.retracted_overflow_digest = None;
                tc.unknown_overflow_digest = None;
            }
        }

        // Reclassify upgraded or newly-targeted unknown entries BEFORE applying delivery removals
        // so an event moved across threads by a fork cannot be reinserted after delivery removes it.
        reclassify_upgraded_unknowns(self, fresh_proj, caller);

        let verified_by_thread: BTreeMap<EventId, BTreeSet<EventId>> = delta
            .threads
            .iter()
            .map(|(&thread_uid, tdelta)| {
                let verified = tdelta
                    .delivered_events
                    .iter()
                    .filter_map(|&(id, dig)| {
                        (ancestry.ancestry_digest(id) == Some(dig)).then_some(id)
                    })
                    .collect();
                (thread_uid, verified)
            })
            .collect();

        for verified in verified_by_thread.values() {
            for &id in verified {
                self.unassigned_unknown.remove(&id);
                for tc in self.threads.values_mut() {
                    tc.deferred_retracted.remove(&id);
                    tc.deferred_unknown.remove(&id);
                }
            }
        }

        let flaws: Vec<(EventId, Option<EventId>)> = ancestry
            .placed_events()
            .filter_map(|(id, ev)| match ev.kind {
                PlacedKind::Flaw { target } => Some((id, target)),
                _ => None,
            })
            .collect();

        for (&thread_uid, verified_delivered) in &verified_by_thread {
            // Recompute maximal surviving heads directly from verified_delivered: because
            // ancestry_digest is transitive, verified_delivered is downward-closed within the
            // delivered prefix, so trimming a leaf preserves unchanged delivered ancestors.
            let surviving_delivered = maximal_ids(ancestry, verified_delivered.iter().copied());
            if surviving_delivered.is_empty() {
                continue;
            }

            let tc = self.threads.entry(thread_uid).or_default();
            let merged_ids = maximal_ids(
                ancestry,
                pre.thread_heads(thread_uid)
                    .iter()
                    .copied()
                    .chain(surviving_delivered.iter().copied()),
            );
            tc.heads = head_refs_from_ids(ancestry, &merged_ids);

            record_passed_over_events(
                self,
                &CommitContext {
                    proj: fresh_proj,
                    caller,
                    pre: &pre,
                    flaws: &flaws,
                },
                thread_uid,
                verified_delivered,
                &surviving_delivered,
            );
        }

        enforce_caps(self, fresh_proj, caps);
    }
}

struct CommitContext<'a> {
    proj: &'a BoardProjection,
    caller: &'a BoardCaller,
    pre: &'a ValidatedCoverage,
    flaws: &'a [(EventId, Option<EventId>)],
}

fn record_passed_over_events(
    cursor: &mut BoardCursor,
    ctx: &CommitContext<'_>,
    thread_uid: EventId,
    verified_delivered: &BTreeSet<EventId>,
    surviving_delivered: &[EventId],
) {
    let ancestry = ctx.proj.ancestry();
    let tc = cursor.threads.entry(thread_uid).or_default();
    if let Some(thread) = ctx.proj.thread(thread_uid) {
        for &msg_uid in &thread.message_order {
            if verified_delivered.contains(&msg_uid) {
                continue;
            }
            // Record all passed-over retracted messages caller-agnostically (so handle->session
            // seeding preserves retracted sibling-session messages), plus any active non-owned
            // message restored between plan and commit.
            if let Some(msg) = ctx.proj.message(msg_uid)
                && (msg.is_retracted() || !ctx.caller.owns(&msg.actor))
                && !ctx.pre.covers(ancestry, thread_uid, msg_uid)
                && surviving_delivered
                    .iter()
                    .any(|&h| ancestry.reaches_or_eq(h, msg_uid))
                && (tc.retracted_overflow_digest.is_none() || !msg.is_retracted())
            {
                tc.deferred_retracted.insert(msg_uid);
            }
        }
        // Unconditionally capture any newly passed-over standalone thread_await op that became
        // actionable between plan and commit (e.g. via concurrent answer retraction or ask).
        let tctx = ThreadContext::for_thread(ctx.proj, thread, ctx.caller, None);
        for op in &thread.await_ops {
            if verified_delivered.contains(&op.event_id)
                || ctx.pre.covers(ancestry, thread_uid, op.event_id)
                || !surviving_delivered
                    .iter()
                    .any(|&h| ancestry.reaches_or_eq(h, op.event_id))
            {
                continue;
            }
            if classify_standalone_await_tag(thread, op, ctx.caller, tctx).is_some() {
                tc.deferred_unknown.insert(op.event_id);
            }
        }
    }

    for &(flaw_id, flaw_target) in ctx.flaws {
        if verified_delivered.contains(&flaw_id)
            || ctx.pre.covers(ancestry, thread_uid, flaw_id)
            || !surviving_delivered
                .iter()
                .any(|&h| ancestry.reaches_or_eq(h, flaw_id))
        {
            continue;
        }
        match resolve_flaw_thread(ctx.proj, flaw_target) {
            Some(tid) if tid == thread_uid => {
                if tc.unknown_overflow_digest.is_none() {
                    tc.deferred_unknown.insert(flaw_id);
                }
            }
            None => {
                if cursor.unassigned_unknown_overflow_digest.is_none() {
                    cursor.unassigned_unknown.insert(flaw_id);
                }
            }
            Some(_) => {}
        }
    }
}

fn clear_invalidated_overflows(cursor: &mut BoardCursor, pre: &ValidatedCoverage) {
    if pre.unassigned_overflow_invalidated {
        cursor.unassigned_unknown_overflow_digest = None;
        for tc in cursor.threads.values_mut() {
            tc.heads.clear();
            tc.retracted_overflow_digest = None;
            tc.unknown_overflow_digest = None;
        }
        return;
    }
    for &tid in &pre.retracted_overflow_invalidated {
        if let Some(tc) = cursor.threads.get_mut(&tid) {
            tc.heads.clear();
            tc.retracted_overflow_digest = None;
            tc.unknown_overflow_digest = None;
        }
    }
    for &tid in &pre.unknown_overflow_invalidated {
        if let Some(tc) = cursor.threads.get_mut(&tid) {
            tc.heads.clear();
            tc.retracted_overflow_digest = None;
            tc.unknown_overflow_digest = None;
        }
    }
}

enum UpgradedAction {
    KeepInPlace,
    MoveToUnassigned,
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
        // Vanished from ancestry (e.g. foreign fork dropped it); prune unless still pending.
        return if fresh_proj.pending().binary_search(&event_id).is_ok() {
            UpgradedAction::KeepInPlace
        } else {
            UpgradedAction::Prune
        };
    };
    if let PlacedKind::Flaw { target } = node.kind {
        return match resolve_flaw_thread(fresh_proj, target) {
            Some(tid) => UpgradedAction::MoveToThreadUnknown(tid),
            None => UpgradedAction::MoveToUnassigned,
        };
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
        if let AwaitOpKind::ThreadAwait {
            await_add, kind, ..
        } = &op.kind
            && (await_add.iter().any(|h| h == caller.handle()) || kind.is_some())
        {
            // Preserve deferred asks/escalations even while temporarily inactive (e.g. an answer
            // restored and later retracted again) until actually delivered.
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
            UpgradedAction::KeepInPlace | UpgradedAction::MoveToUnassigned => {}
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
                UpgradedAction::MoveToUnassigned => {
                    if let Some(tc) = cursor.threads.get_mut(&thread_uid) {
                        tc.deferred_unknown.remove(&id);
                    }
                    cursor.unassigned_unknown.insert(id);
                }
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

pub(super) fn enforce_caps(
    cursor: &mut BoardCursor,
    projection: &BoardProjection,
    caps: DeliveryCaps,
) {
    // Pass 1: apply per-thread cap reductions and clear heads/digests cleanly before recomputing
    // any digests, so Pass 2 always hashes against final post-mutation coverage.
    let mut need_ret_digest = BTreeSet::new();
    let mut need_unk_digest = BTreeSet::new();
    for (&thread_uid, tc) in &mut cursor.threads {
        if tc.retracted_overflow_digest.is_some()
            || tc.deferred_retracted.len() > caps.max_deferred_per_thread
        {
            tc.deferred_retracted.retain(|&id| {
                projection
                    .message(id)
                    .is_some_and(|msg| !msg.is_retracted())
            });
            if tc.deferred_retracted.len() > caps.max_deferred_per_thread {
                tc.deferred_retracted.clear();
                tc.heads.clear();
                tc.retracted_overflow_digest = None;
                tc.unknown_overflow_digest = None;
            } else if !tc.heads.is_empty() {
                need_ret_digest.insert(thread_uid);
            }
        }
        if tc.unknown_overflow_digest.is_some()
            || tc.deferred_unknown.len() > caps.max_deferred_per_thread
        {
            tc.deferred_unknown.retain(|&id| {
                projection
                    .ancestry()
                    .get(id)
                    .is_some_and(|node| !matches!(node.kind, PlacedKind::Flaw { .. }))
            });
            if tc.deferred_unknown.len() > caps.max_deferred_per_thread {
                tc.deferred_unknown.clear();
                tc.heads.clear();
                tc.retracted_overflow_digest = None;
                tc.unknown_overflow_digest = None;
                need_ret_digest.remove(&thread_uid);
            } else if !tc.heads.is_empty() {
                need_unk_digest.insert(thread_uid);
            }
        }
        if tc.heads.is_empty() {
            // Without thread heads nothing beyond baseline_heads is covered here, so drop any
            // deferred entries and overflow digests rather than retaining unbounded headless state.
            tc.deferred_retracted.clear();
            tc.deferred_unknown.clear();
            tc.retracted_overflow_digest = None;
            tc.unknown_overflow_digest = None;
            need_ret_digest.remove(&thread_uid);
            need_unk_digest.remove(&thread_uid);
        }
    }
    cursor.threads.retain(|_, tc| !tc.is_empty());

    // Pass 2: compute fresh post-mutation coverage once and update all active overflow digests.
    let post = ValidatedCoverage::validate(cursor, projection.ancestry());
    for (&thread_uid, tc) in &mut cursor.threads {
        if need_ret_digest.contains(&thread_uid) {
            tc.retracted_overflow_digest =
                Some(digest_thread_retracted(&post, projection, thread_uid));
        }
        if need_unk_digest.contains(&thread_uid) {
            tc.unknown_overflow_digest = Some(digest_thread_flaws(&post, projection, thread_uid));
        }
    }
    if cursor.threads.values().all(|tc| tc.heads.is_empty()) {
        cursor.unassigned_unknown.clear();
        cursor.unassigned_unknown_overflow_digest = None;
    } else if cursor.unassigned_unknown_overflow_digest.is_some()
        || cursor.unassigned_unknown.len() > caps.max_unassigned_unknown
    {
        cursor.unassigned_unknown.clear();
        cursor.unassigned_unknown_overflow_digest =
            Some(digest_unassigned_flaws(&post, projection));
    }
}
