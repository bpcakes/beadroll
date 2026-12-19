use std::cell::LazyCell;
use std::collections::{BTreeMap, BTreeSet};

use sha2::{Digest as _, Sha256};

use super::{
    BASELINE_WINDOW_MS, BoardCaller, BoardCursor, DeliveryCaps, HeadRef, ThreadCursor,
    commit::enforce_caps,
};
use crate::board::ancestry::{BoardAncestry, PlacedKind, maximal_ids};
use crate::board::digest::Digest128;
use crate::board::event::ThreadStatus;
use crate::board::state::{BoardProjection, BoardThread};
use crate::id::EventId;

pub fn resolve_flaw_thread(
    projection: &BoardProjection,
    target: Option<EventId>,
) -> Option<EventId> {
    let target = target?;
    if projection.threads().contains_key(&target) {
        return Some(target);
    }
    projection.message(target).map(|msg| msg.thread_uid)
}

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
    coverage: &ValidatedCoverage,
    projection: &BoardProjection,
    thread_uid: EventId,
) -> Digest128 {
    let ancestry = projection.ancestry();
    let mut ids = Vec::new();
    if let Some(thread) = projection.thread(thread_uid) {
        for &msg_uid in &thread.message_order {
            if let Some(msg) = projection.message(msg_uid)
                && msg.is_retracted()
                && coverage.covers_by_thread_only(ancestry, thread_uid, msg_uid)
            {
                ids.push(msg_uid);
            }
        }
    }
    ids.sort_unstable();
    digest_sorted_ids(b"beadroll-board-deferred-retracted-v1", &ids)
}

pub(super) fn digest_thread_unknowns(
    coverage: &ValidatedCoverage,
    projection: &BoardProjection,
    thread_uid: EventId,
    caller: &BoardCaller,
) -> Digest128 {
    let ancestry = projection.ancestry();
    let mut ids: Vec<EventId> = ancestry
        .placed_events()
        .filter_map(|(id, ev)| match ev.kind {
            PlacedKind::Flaw { target }
                if resolve_flaw_thread(projection, target) == Some(thread_uid)
                    && coverage.covers_by_thread_only(ancestry, thread_uid, id) =>
            {
                Some(id)
            }
            _ => None,
        })
        .collect();
    if let Some(thread) = projection.thread(thread_uid) {
        ids.extend(
            super::asks::hidden_asks(projection, thread, caller)
                .map(|op| op.event_id)
                .filter(|&id| coverage.covers_by_thread_only(ancestry, thread_uid, id)),
        );
    }
    ids.sort_unstable();
    digest_sorted_ids(b"beadroll-board-deferred-unknown-v1", &ids)
}

pub(super) fn digest_unassigned_flaws(
    coverage: &ValidatedCoverage,
    projection: &BoardProjection,
) -> Digest128 {
    let ancestry = projection.ancestry();
    let mut ids: Vec<EventId> = ancestry
        .placed_events()
        .filter_map(|(id, ev)| match ev.kind {
            PlacedKind::Flaw { target }
                if resolve_flaw_thread(projection, target).is_none()
                    && coverage.any_thread_head_covers_only(ancestry, id) =>
            {
                Some(id)
            }
            _ => None,
        })
        .collect();
    ids.sort_unstable();
    digest_sorted_ids(b"beadroll-board-unassigned-unknown-v1", &ids)
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ValidatedCoverage {
    pub baseline: Vec<EventId>,
    pub baseline_mismatched: BTreeSet<EventId>,
    pub threads: BTreeMap<EventId, Vec<EventId>>,
    pub thread_mismatched: BTreeMap<EventId, BTreeSet<EventId>>,
    pub unassigned_overflow_invalidated: bool,
    pub retracted_overflow_invalidated: BTreeSet<EventId>,
    pub unknown_overflow_invalidated: BTreeSet<EventId>,
}

impl ValidatedCoverage {
    pub fn validate(cursor: &BoardCursor, ancestry: &BoardAncestry) -> Self {
        let (baseline_candidates, baseline_mismatched) =
            validate_head_refs(&cursor.baseline_heads, ancestry);
        let baseline = filter_and_maximize(ancestry, baseline_candidates, &baseline_mismatched);

        let mut threads = BTreeMap::new();
        let mut thread_mismatched = BTreeMap::new();
        for (&thread_uid, tc) in &cursor.threads {
            let (candidates, mismatched) = validate_head_refs(&tc.heads, ancestry);
            let combined: BTreeSet<EventId> =
                baseline_mismatched.union(&mismatched).copied().collect();
            let valid = filter_and_maximize(ancestry, candidates, &combined);
            if !valid.is_empty() {
                threads.insert(thread_uid, valid);
            }
            if !mismatched.is_empty() {
                thread_mismatched.insert(thread_uid, mismatched);
            }
        }

        Self {
            baseline,
            baseline_mismatched,
            threads,
            thread_mismatched,
            unassigned_overflow_invalidated: false,
            retracted_overflow_invalidated: BTreeSet::new(),
            unknown_overflow_invalidated: BTreeSet::new(),
        }
    }

    pub fn validate_with_projection(cursor: &BoardCursor, projection: &BoardProjection) -> Self {
        let mut cov = Self::validate(cursor, projection.ancestry());
        if let Some(expected) = cursor.unassigned_unknown_overflow_digest
            && digest_unassigned_flaws(&cov, projection) != expected
        {
            cov.threads.clear();
            cov.unassigned_overflow_invalidated = true;
            return cov;
        }
        let caller = LazyCell::new(|| cursor.board_caller());
        for (&thread_uid, tc) in &cursor.threads {
            let mut invalidated = false;
            if let Some(expected) = tc.retracted_overflow_digest
                && digest_thread_retracted(&cov, projection, thread_uid) != expected
            {
                cov.retracted_overflow_invalidated.insert(thread_uid);
                invalidated = true;
            }
            if let Some(expected) = tc.unknown_overflow_digest
                && caller.as_ref().is_none_or(|caller| {
                    digest_thread_unknowns(&cov, projection, thread_uid, caller) != expected
                })
            {
                cov.unknown_overflow_invalidated.insert(thread_uid);
                invalidated = true;
            }
            if invalidated {
                cov.threads.remove(&thread_uid);
            }
        }
        cov
    }

    pub fn any_thread_head_covers_only(&self, ancestry: &BoardAncestry, event_id: EventId) -> bool {
        if self
            .baseline
            .iter()
            .any(|&h| ancestry.reaches_or_eq(h, event_id))
        {
            return false;
        }
        self.threads
            .values()
            .any(|heads| heads.iter().any(|&h| ancestry.reaches_or_eq(h, event_id)))
    }

    pub fn thread_heads(&self, thread_uid: EventId) -> &[EventId] {
        self.threads.get(&thread_uid).map_or(&[], Vec::as_slice)
    }

    pub fn covers_by_baseline(
        &self,
        ancestry: &BoardAncestry,
        thread_uid: EventId,
        event_id: EventId,
    ) -> bool {
        let mismatched = self.thread_mismatched.get(&thread_uid);
        self.baseline.iter().any(|&head| {
            let invalidated = mismatched.is_some_and(|bad| {
                bad.iter()
                    .any(|&bad_id| ancestry.reaches_or_eq(head, bad_id))
            });
            !invalidated && ancestry.reaches_or_eq(head, event_id)
        })
    }

    pub fn covers_by_thread_only(
        &self,
        ancestry: &BoardAncestry,
        thread_uid: EventId,
        event_id: EventId,
    ) -> bool {
        !self.covers_by_baseline(ancestry, thread_uid, event_id)
            && self
                .thread_heads(thread_uid)
                .iter()
                .any(|&head| ancestry.reaches_or_eq(head, event_id))
    }

    pub fn covers(&self, ancestry: &BoardAncestry, thread_uid: EventId, event_id: EventId) -> bool {
        self.covers_by_baseline(ancestry, thread_uid, event_id)
            || self
                .thread_heads(thread_uid)
                .iter()
                .any(|&head| ancestry.reaches_or_eq(head, event_id))
    }
}

fn validate_head_refs(
    heads: &[HeadRef],
    ancestry: &BoardAncestry,
) -> (Vec<EventId>, BTreeSet<EventId>) {
    let mut valid = Vec::new();
    let mut mismatched = BTreeSet::new();
    for head in heads {
        if let Some(actual) = ancestry.ancestry_digest(head.id) {
            if actual == head.ancestry_digest {
                valid.push(head.id);
            } else {
                mismatched.insert(head.id);
            }
            continue;
        }
        // Head absent from ancestry (e.g. foreign fork trimmed it): degrade only to deps
        // whose current ancestry_digest matches the stored dep ancestry_digest.
        for dep in &head.deps {
            if let Some(actual) = ancestry.ancestry_digest(dep.id) {
                if actual == dep.ancestry_digest {
                    valid.push(dep.id);
                } else {
                    mismatched.insert(dep.id);
                }
            }
        }
    }
    (valid, mismatched)
}

fn filter_and_maximize(
    ancestry: &BoardAncestry,
    candidates: Vec<EventId>,
    mismatched: &BTreeSet<EventId>,
) -> Vec<EventId> {
    if mismatched.is_empty() {
        return maximal_ids(ancestry, candidates);
    }
    let surviving = candidates.into_iter().filter(|&head| {
        !mismatched
            .iter()
            .any(|&bad_id| ancestry.reaches_or_eq(head, bad_id))
    });
    maximal_ids(ancestry, surviving)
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
        let placed: Vec<(EventId, &[EventId], PlacedKind)> = ancestry
            .placed_events()
            .map(|(id, ev)| (id, &ev.deps[..], ev.kind))
            .collect();
        let (old, baseline_heads) = compute_downward_closed_old(ancestry, &placed, now_ms);
        let recent_flaws: Vec<(EventId, Option<EventId>)> = placed
            .iter()
            .enumerate()
            .filter_map(|(idx, &(id, _, kind))| match kind {
                PlacedKind::Flaw { target } if !old[idx] => Some((id, target)),
                _ => None,
            })
            .collect();

        let mut cursor = Self::empty(caller, now_ms);
        cursor.baseline_heads = baseline_heads;
        seed_closed_threads(&mut cursor, projection, &old, &recent_flaws);
        enforce_caps(&mut cursor, projection, caller, caps);
        cursor
    }
}

fn compute_downward_closed_old(
    ancestry: &BoardAncestry,
    placed: &[(EventId, &[EventId], PlacedKind)],
    now_ms: u64,
) -> (Vec<bool>, Vec<HeadRef>) {
    let cutoff_ms = now_ms.saturating_sub(BASELINE_WINDOW_MS);
    let count = placed.len();

    // Reverse topological pass: mark events that have a placed descendant older than 24h,
    // stopping propagation at honest in-window events so a slow-clock grandchild cannot swallow
    // a fast-clock recent ancestor through an honest recent reply.
    let mut has_old_descendant = vec![false; count];
    for idx in (0..count).rev() {
        let (id, deps, _) = placed[idx];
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
        let (id, deps, _) = placed[idx];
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
        Self::seed_matching(ancestry, thread, |_| true)
    }

    fn seed_matching(
        ancestry: &BoardAncestry,
        thread: &BoardThread,
        include: impl Fn(EventId) -> bool,
    ) -> Self {
        let ids = thread
            .message_order
            .iter()
            .copied()
            .chain(thread.status_heads.iter().map(|(&id, _)| id))
            .chain(thread.kind_heads.iter().map(|(&id, _)| id))
            .chain(thread.await_ops.iter().map(|op| op.event_id))
            .filter(|&id| include(id));
        Self {
            heads: head_refs_from_ids(ancestry, &maximal_ids(ancestry, ids)),
            ..Self::default()
        }
    }
}

fn seed_closed_threads(
    cursor: &mut BoardCursor,
    projection: &BoardProjection,
    old: &[bool],
    recent_flaws: &[(EventId, Option<EventId>)],
) {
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
        let mut tc = ThreadCursor::seed_matching(ancestry, thread, |id| {
            ancestry.index_of(id).is_some_and(|idx| !old[idx])
        });
        if tc.heads.is_empty() {
            continue;
        }
        let covered = |id| {
            tc.heads
                .iter()
                .any(|head| ancestry.reaches_or_eq(head.id, id))
        };
        for &msg_uid in &thread.message_order {
            if ancestry.index_of(msg_uid).is_some_and(|idx| old[idx]) {
                continue;
            }
            // Record all covered retracted messages (caller-agnostically) so handle->session
            // seeding preserves retracted sibling-session messages until undone.
            if let Some(msg) = projection.message(msg_uid)
                && msg.is_retracted()
                && covered(msg_uid)
            {
                tc.deferred_retracted.insert(msg_uid);
            }
        }
        for &(flaw_id, flaw_target) in recent_flaws {
            if !covered(flaw_id) {
                continue;
            }
            match resolve_flaw_thread(projection, flaw_target) {
                Some(tid) if tid == thread_uid => {
                    tc.deferred_unknown.insert(flaw_id);
                }
                None => {
                    cursor.unassigned_unknown.insert(flaw_id);
                }
                Some(_) => {}
            }
        }
        cursor.threads.insert(thread_uid, tc);
    }
}
