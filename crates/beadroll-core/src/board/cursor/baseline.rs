use sha2::{Digest as _, Sha256};

use super::coverage::{CoveredHeads, ValidatedCoverage};
use super::flaws::FlawIndex;
use super::{
    BASELINE_WINDOW_MS, BoardCaller, BoardCursor, DeliveryCaps, HeadRef, ThreadCursor,
    commit::enforce_caps,
};
use crate::board::ancestry::{BoardAncestry, maximal_ids};
use crate::board::digest::Digest128;
use crate::board::event::ThreadStatus;
use crate::board::state::{BoardProjection, BoardThread};
use crate::id::EventId;

pub(super) fn head_refs_from_ids(ancestry: &BoardAncestry, ids: &[EventId]) -> Vec<HeadRef> {
    let mut refs: Vec<HeadRef> = ids
        .iter()
        .filter_map(|&id| HeadRef::from_ancestry(ancestry, id))
        .collect();
    refs.sort_unstable_by_key(|head| head.id);
    refs
}

pub(super) fn digest_sorted_ids(tag: &[u8], ids: &[EventId]) -> Digest128 {
    let mut hasher = Sha256::new();
    hasher.update(tag);
    hasher.update((ids.len() as u64).to_be_bytes());
    for &id in ids {
        hasher.update(id.as_u128().to_be_bytes());
    }
    let full = hasher.finalize();
    let mut truncated = [0u8; 16];
    truncated.copy_from_slice(&full[..16]);
    Digest128::from_bytes(truncated)
}

pub(super) fn digest_thread_retracted(
    coverage: &ValidatedCoverage<'_>,
    projection: &BoardProjection,
    thread_uid: EventId,
) -> Digest128 {
    let mut ids = Vec::new();
    if let Some(thread) = projection.thread(thread_uid) {
        for &msg_uid in &thread.message_order {
            if let Some(msg) = projection.message(msg_uid)
                && msg.is_retracted()
                && coverage.covers_by_thread_only(thread_uid, msg_uid)
            {
                ids.push(msg_uid);
            }
        }
    }
    ids.sort_unstable();
    digest_sorted_ids(b"beadroll-board-deferred-retracted-v1", &ids)
}

impl BoardCursor {
    pub fn seed_initial(projection: &BoardProjection, caller: &BoardCaller, now_ms: u64) -> Self {
        Self::seed_initial_with_caps(projection, caller, now_ms, DeliveryCaps::default())
    }

    pub fn seed_initial_with_caps(
        projection: &BoardProjection,
        caller: &BoardCaller,
        now_ms: u64,
        caps: DeliveryCaps,
    ) -> Self {
        let ancestry = projection.ancestry();
        let placed: Vec<(EventId, &[EventId])> = ancestry
            .placed_events()
            .map(|(id, ev)| (id, &ev.deps[..]))
            .collect();
        let (old, baseline_heads) = compute_downward_closed_old(ancestry, &placed, now_ms);
        let flaws = FlawIndex::new(projection);
        let mut cursor = Self::empty(caller, now_ms);
        cursor.baseline_heads = baseline_heads;
        seed_closed_threads(&mut cursor, &flaws, &old);
        enforce_caps(&mut cursor, &flaws, caller, caps);
        cursor
    }
}

fn compute_downward_closed_old(
    ancestry: &BoardAncestry,
    placed: &[(EventId, &[EventId])],
    now_ms: u64,
) -> (Vec<bool>, Vec<HeadRef>) {
    let cutoff_ms = now_ms.saturating_sub(BASELINE_WINDOW_MS);
    let count = placed.len();

    // Reverse topological pass: mark events that have a placed descendant older than 24h,
    // stopping propagation at honest in-window events so a slow-clock grandchild cannot swallow
    // a fast-clock recent ancestor through an honest recent reply.
    let mut has_old_descendant = vec![false; count];
    for idx in (0..count).rev() {
        let (id, deps) = placed[idx];
        let millis = id.millis();
        let propagates = millis < cutoff_ms || (millis > now_ms && has_old_descendant[idx]);
        if !propagates {
            continue;
        }
        for &dep_id in deps {
            if let Some(dep_idx) = ancestry.index_of(dep_id)
                && let Some(slot) = has_old_descendant.get_mut(dep_idx)
            {
                *slot = true;
            }
        }
    }

    // Forward topological pass: largest downward-closed prefix where every event and all
    // ancestors are old (with future-stamped defense when an old placed descendant exists).
    let mut old = vec![false; count];
    for idx in 0..count {
        let (id, deps) = placed[idx];
        let millis = id.millis();
        let node_old = millis < cutoff_ms || (millis > now_ms && has_old_descendant[idx]);
        if !node_old {
            continue;
        }
        if deps
            .iter()
            .all(|&dep_id| ancestry.index_of(dep_id).is_some_and(|i| old[i]))
        {
            old[idx] = true;
        }
    }

    // In a downward-closed subset, a node is maximal iff no member lists it in its deps.
    let mut covered_in_old = vec![false; count];
    for idx in 0..count {
        if !old[idx] {
            continue;
        }
        for &dep_id in placed[idx].1 {
            if let Some(dep_idx) = ancestry.index_of(dep_id)
                && let Some(slot) = covered_in_old.get_mut(dep_idx)
            {
                *slot = true;
            }
        }
    }

    let baseline_ids: Vec<EventId> = (0..count)
        .filter_map(|idx| (old[idx] && !covered_in_old[idx]).then_some(placed[idx].0))
        .collect();
    (old, head_refs_from_ids(ancestry, &baseline_ids))
}

impl ThreadCursor {
    pub fn at_frontier(ancestry: &BoardAncestry, thread: &BoardThread) -> Self {
        Self::from_heads(ancestry, &Self::matching_heads(ancestry, thread, |_| true))
    }

    fn matching_heads(
        ancestry: &BoardAncestry,
        thread: &BoardThread,
        include: impl Fn(EventId) -> bool,
    ) -> Vec<EventId> {
        let ids = thread
            .message_order
            .iter()
            .copied()
            .chain(thread.status_heads.iter().map(|(&id, _)| id))
            .chain(thread.kind_heads.iter().map(|(&id, _)| id))
            .chain(thread.await_ops.iter().map(|op| op.event_id))
            .filter(|&id| include(id));
        maximal_ids(ancestry, ids)
    }

    fn from_heads(ancestry: &BoardAncestry, heads: &[EventId]) -> Self {
        Self {
            heads: head_refs_from_ids(ancestry, heads),
            ..Self::default()
        }
    }
}

fn seed_closed_threads(cursor: &mut BoardCursor, flaws: &FlawIndex<'_>, old: &[bool]) {
    let projection = flaws.projection;
    let ancestry = projection.ancestry();
    // Seed currently resolved/archived threads strictly into per-thread heads, never global
    // baseline_heads, so recent unrelated open-thread messages are never swallowed.
    for (&thread_uid, thread) in projection.threads() {
        if !matches!(
            thread.status(),
            ThreadStatus::Resolved | ThreadStatus::Archived
        ) {
            continue;
        }
        let ids = ThreadCursor::matching_heads(ancestry, thread, |id| {
            ancestry.index_of(id).is_some_and(|idx| !old[idx])
        });
        if ids.is_empty() {
            continue;
        }
        let mut tc = ThreadCursor::from_heads(ancestry, &ids);
        let covered = CoveredHeads::new(ancestry, ids);
        for &msg_uid in &thread.message_order {
            if ancestry.index_of(msg_uid).is_some_and(|idx| old[idx]) {
                continue;
            }
            // Record all covered retracted messages (caller-agnostically) so handle->session
            // seeding preserves retracted sibling-session messages until undone.
            if let Some(msg) = projection.message(msg_uid)
                && msg.is_retracted()
                && covered.covers(msg_uid)
            {
                tc.deferred_retracted.insert(msg_uid);
            }
        }
        let recent_covered = |&id: &EventId| {
            ancestry.index_of(id).is_some_and(|idx| !old[idx]) && covered.covers(id)
        };
        tc.deferred_unknown
            .extend(flaws.ids(Some(thread_uid)).filter(recent_covered));
        cursor
            .unassigned_unknown
            .extend(flaws.ids(None).filter(recent_covered));
        cursor.threads.insert(thread_uid, tc);
    }
}
