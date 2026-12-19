use std::cell::LazyCell;
use std::collections::{BTreeMap, BTreeSet};

use super::asks;
use super::baseline::{
    ValidatedCoverage, digest_thread_retracted, digest_thread_unknowns, digest_unassigned_flaws,
    head_refs_from_ids, resolve_flaw_thread,
};
use super::{
    BoardCaller, BoardCursor, DEFAULT_MAX_DEFERRED_PER_THREAD, DEFAULT_MAX_UNASSIGNED_UNKNOWN,
    ThreadContext,
};
use crate::board::ancestry::{PlacedKind, maximal_ids};
use crate::board::awaiting::{AwaitOpKind, AwaitOpRecord};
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

        remove_delivered(self, &verified_by_thread);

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

        enforce_caps(self, fresh_proj, caller, caps);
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
            if asks::should_defer(thread, op, ctx.caller, tctx) {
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

fn remove_delivered(cursor: &mut BoardCursor, by_thread: &BTreeMap<EventId, BTreeSet<EventId>>) {
    let Some((_, first)) = by_thread.first_key_value() else {
        return;
    };
    let all = LazyCell::new(|| {
        by_thread
            .values()
            .flatten()
            .copied()
            .collect::<BTreeSet<_>>()
    });
    let remove = |deferred: &mut BTreeSet<EventId>| {
        if deferred.is_empty() {
            return;
        }
        let verified = if by_thread.len() == 1 { first } else { &all };
        if verified.len() <= deferred.len() {
            for id in verified.iter() {
                deferred.remove(id);
            }
        } else {
            deferred.retain(|id| !verified.contains(id));
        }
    };
    remove(&mut cursor.unassigned_unknown);
    for tc in cursor.threads.values_mut() {
        remove(&mut tc.deferred_retracted);
        remove(&mut tc.deferred_unknown);
    }
}

enum UpgradedAction {
    KeepInPlace,
    MoveToUnassigned,
    MoveToThreadUnknown(EventId),
    MoveToThreadRetracted(EventId),
    FindAsk,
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
    UpgradedAction::FindAsk
}

fn keep_deferred_ask(
    projection: &BoardProjection,
    caller: &BoardCaller,
    thread_uid: EventId,
    op: &AwaitOpRecord,
) -> bool {
    let AwaitOpKind::ThreadAwait {
        await_add, kind, ..
    } = &op.kind
    else {
        return false;
    };
    !caller.owns(&op.actor)
        && (projection.root_retracted(thread_uid)
            || kind.is_some()
            || await_add.iter().any(|h| h == caller.handle()))
}

fn reclassify_upgraded_unknowns(
    cursor: &mut BoardCursor,
    fresh_proj: &BoardProjection,
    caller: &BoardCaller,
) {
    let mut unassigned = Vec::new();
    let mut unknown = Vec::new();
    let mut retracted = Vec::new();
    let mut missing = BTreeSet::new();
    let mut retain = |source: Option<EventId>, id| {
        match classify_upgraded_id(fresh_proj, caller, id) {
            UpgradedAction::KeepInPlace => return true,
            UpgradedAction::Prune => return false,
            UpgradedAction::MoveToUnassigned if source.is_none() => return true,
            UpgradedAction::MoveToUnassigned => unassigned.push(id),
            UpgradedAction::MoveToThreadUnknown(tid) if source == Some(tid) => return true,
            UpgradedAction::MoveToThreadUnknown(tid) => unknown.push((tid, id)),
            UpgradedAction::MoveToThreadRetracted(tid) => retracted.push((tid, id)),
            UpgradedAction::FindAsk => {
                if let Some(thread) = source.and_then(|tid| fresh_proj.thread(tid))
                    && let Ok(i) = thread.await_ops.binary_search_by_key(&id, |op| op.event_id)
                {
                    return keep_deferred_ask(fresh_proj, caller, thread.uid, &thread.await_ops[i]);
                }
                missing.insert(id);
            }
        }
        false
    };
    cursor.unassigned_unknown.retain(|&id| retain(None, id));
    for (&tid, tc) in &mut cursor.threads {
        tc.deferred_unknown.retain(|&id| retain(Some(tid), id));
    }

    // Only moved or newly classified asks need a search outside their original thread.
    for (&tid, thread) in fresh_proj.threads() {
        if missing.is_empty() {
            break;
        }
        for op in &thread.await_ops {
            if missing.remove(&op.event_id) && keep_deferred_ask(fresh_proj, caller, tid, op) {
                unknown.push((tid, op.event_id));
            }
        }
    }
    cursor.unassigned_unknown.extend(unassigned);
    for (tid, id) in unknown {
        cursor
            .threads
            .entry(tid)
            .or_default()
            .deferred_unknown
            .insert(id);
    }
    for (tid, id) in retracted {
        cursor
            .threads
            .entry(tid)
            .or_default()
            .deferred_retracted
            .insert(id);
    }
}

pub(super) fn enforce_caps(
    cursor: &mut BoardCursor,
    projection: &BoardProjection,
    caller: &BoardCaller,
    caps: DeliveryCaps,
) {
    // Apply every cap before hashing the resulting coverage.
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
        if asks::compact_unknowns(
            tc,
            projection,
            thread_uid,
            caller,
            caps.max_deferred_per_thread,
        ) {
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
            tc.unknown_overflow_digest = Some(digest_thread_unknowns(
                &post,
                projection,
                thread_uid,
                &cursor.handle,
            ));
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
