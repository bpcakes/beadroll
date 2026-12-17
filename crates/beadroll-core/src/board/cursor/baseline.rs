use std::collections::{BTreeMap, BTreeSet};

use super::{
    BASELINE_WINDOW_MS, BoardCaller, BoardCursor, DeliveryCaps, HeadRef, ThreadCursor,
    commit::enforce_caps,
};
use crate::board::ancestry::{BoardAncestry, PlacedKind};
use crate::board::event::ThreadStatus;
use crate::board::state::BoardProjection;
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

pub(super) fn maximal_ids(
    ancestry: &BoardAncestry,
    ids: impl IntoIterator<Item = EventId>,
) -> Vec<EventId> {
    let mut unique: Vec<EventId> = ids
        .into_iter()
        .filter(|id| ancestry.contains(*id))
        .collect();
    unique.sort_unstable();
    unique.dedup();
    if unique.len() <= 1 {
        return unique;
    }
    if unique.len() <= 8 {
        let mut out = Vec::with_capacity(unique.len());
        for &id in &unique {
            if !unique.iter().any(|&other| ancestry.reaches(other, id)) {
                out.push(id);
            }
        }
        return out;
    }
    let cover = ancestry.strict_past_clock(unique.iter().copied());
    unique
        .into_iter()
        .filter(|&id| {
            ancestry
                .get(id)
                .is_some_and(|node| !cover.reaches_chain_pos(ancestry, node.chain, node.pos))
        })
        .collect()
}

pub(super) fn head_refs_from_ids(ancestry: &BoardAncestry, ids: &[EventId]) -> Vec<HeadRef> {
    let mut refs: Vec<HeadRef> = ids
        .iter()
        .filter_map(|&id| HeadRef::from_ancestry(ancestry, id))
        .collect();
    refs.sort_unstable_by_key(|head| head.id);
    refs
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ValidatedCoverage {
    pub baseline: Vec<EventId>,
    pub baseline_mismatched: BTreeSet<EventId>,
    pub threads: BTreeMap<EventId, Vec<EventId>>,
    pub thread_mismatched: BTreeMap<EventId, BTreeSet<EventId>>,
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
        }
    }

    pub fn baseline_covers(&self, ancestry: &BoardAncestry, event_id: EventId) -> bool {
        self.baseline
            .iter()
            .any(|&head| ancestry.reaches_or_eq(head, event_id))
    }

    pub fn thread_heads(&self, thread_uid: EventId) -> &[EventId] {
        self.threads.get(&thread_uid).map_or(&[], Vec::as_slice)
    }

    pub fn covers(&self, ancestry: &BoardAncestry, thread_uid: EventId, event_id: EventId) -> bool {
        let mismatched = self.thread_mismatched.get(&thread_uid);
        let baseline_hit = self.baseline.iter().any(|&head| {
            let invalidated = mismatched.is_some_and(|bad| {
                bad.iter()
                    .any(|&bad_id| ancestry.reaches_or_eq(head, bad_id))
            });
            !invalidated && ancestry.reaches_or_eq(head, event_id)
        });
        baseline_hit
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
        enforce_caps(&mut cursor, ancestry, caps);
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

    // Reverse topological pass: mark events that have a placed descendant older than 24h.
    let mut has_old_descendant = vec![false; count];
    for idx in (0..count).rev() {
        let (id, deps, _) = placed[idx];
        if id.millis() >= cutoff_ms && !has_old_descendant[idx] {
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
        let uncovered = thread
            .message_order
            .iter()
            .copied()
            .chain(thread.status_heads.iter().map(|(&id, _)| id))
            .chain(thread.kind_heads.iter().map(|(&id, _)| id))
            .chain(thread.await_ops.iter().map(|op| op.event_id))
            .filter(|&id| ancestry.index_of(id).is_some_and(|idx| !old[idx]));
        let heads = maximal_ids(ancestry, uncovered);
        if heads.is_empty() {
            continue;
        }
        let mut tc = ThreadCursor {
            heads: head_refs_from_ids(ancestry, &heads),
            deferred_retracted: BTreeSet::new(),
            deferred_unknown: BTreeSet::new(),
        };
        for &(flaw_id, flaw_target) in recent_flaws {
            if !heads.iter().any(|&h| ancestry.reaches_or_eq(h, flaw_id)) {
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
