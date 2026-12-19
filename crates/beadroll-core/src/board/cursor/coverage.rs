use std::cell::LazyCell;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use super::baseline::digest_thread_retracted;
use super::flaws::FlawIndex;
use super::{BoardCursor, HeadRef};
use crate::board::ancestry::{
    BoardAncestry, BoardChainId, DIRECT_FRONTIER_LIMIT, MAX_PATCH_LEN, PlacedEvent,
    StrictPastClock, maximal_ids_with_clock,
};
use crate::board::state::BoardProjection;
use crate::id::EventId;

fn inclusive_clock(
    ancestry: &BoardAncestry,
    ids: impl Iterator<Item = EventId>,
) -> StrictPastClock {
    let mut clock = StrictPastClock::default();
    for id in ids {
        clock.add_inclusive(ancestry, id);
    }
    clock
}

#[derive(Clone, Debug)]
pub(super) struct CoveredHeads<'a> {
    ancestry: &'a BoardAncestry,
    ids: Vec<EventId>,
    clock: Option<Arc<StrictPastClock>>,
}

impl<'a> CoveredHeads<'a> {
    pub(super) fn new(ancestry: &'a BoardAncestry, ids: Vec<EventId>) -> Self {
        let clock = (ids.len() > DIRECT_FRONTIER_LIMIT)
            .then(|| Arc::new(inclusive_clock(ancestry, ids.iter().copied())));
        Self {
            ancestry,
            ids,
            clock,
        }
    }

    fn validated(ancestry: &'a BoardAncestry, candidates: impl Iterator<Item = EventId>) -> Self {
        let (ids, past) = maximal_ids_with_clock(ancestry, candidates);
        let clock = past
            .filter(|_| ids.len() > DIRECT_FRONTIER_LIMIT)
            .map(|mut clock| {
                // The strict past of all candidates already covers every dominated tip.
                for tip in ids.iter().filter_map(|&id| ancestry.get(id)) {
                    clock.raise_overlay(tip.chain, tip.pos);
                }
                Arc::new(clock)
            });
        Self {
            ancestry,
            ids,
            clock,
        }
    }

    fn limit_retention(&mut self, spare_entries: &mut usize) {
        let Some(clock) = &self.clock else {
            return;
        };
        // One chain plus a bounded patch per tip is linear in cursor size. Allow
        // all threads together one more ancestry-wide index after normalization.
        let allowance = self.ids.len().saturating_mul(MAX_PATCH_LEN + 1);
        let excess = clock.overlay_len().saturating_sub(allowance);
        match spare_entries.checked_sub(excess) {
            Some(left) => *spare_entries = left,
            None => self.clock = None,
        }
    }

    pub(super) fn covers(&self, id: EventId) -> bool {
        if let Some(clock) = &self.clock {
            self.ancestry
                .get(id)
                .is_some_and(|node| clock.reaches_node(self.ancestry, node))
        } else {
            (self.ids.len() > DIRECT_FRONTIER_LIMIT && self.ids.binary_search(&id).is_ok())
                || self
                    .ids
                    .iter()
                    .any(|&head| self.ancestry.reaches_or_eq(head, id))
        }
    }
}

#[derive(Debug, Default)]
struct Mismatches(BTreeMap<BoardChainId, u32>);

impl Mismatches {
    fn record(&mut self, node: &PlacedEvent) {
        self.0
            .entry(node.chain)
            .and_modify(|pos| *pos = (*pos).min(node.pos))
            .or_insert(node.pos);
    }

    fn excludes(&self, ancestry: &BoardAncestry, id: EventId) -> bool {
        if self.0.is_empty() {
            return false;
        }
        let Some(node) = ancestry.get(id) else {
            return false;
        };
        let view = ancestry.clock_view(node);
        let reaches = |(chain, seen)| self.0.get(&chain).is_some_and(|&min| seen >= min);
        reaches((node.chain, node.pos))
            || view.patch_entries().any(reaches)
            || ancestry.base_reaches_any_chain_pos(view.base, &self.0)
    }
}

#[derive(Debug)]
pub struct ValidatedCoverage<'a> {
    baseline: CoveredHeads<'a>,
    threads: BTreeMap<EventId, CoveredHeads<'a>>,
    thread_mismatched: BTreeMap<EventId, Mismatches>,
    pub unassigned_overflow_invalidated: bool,
    pub retracted_overflow_invalidated: BTreeSet<EventId>,
    pub unknown_overflow_invalidated: BTreeSet<EventId>,
}

impl<'a> ValidatedCoverage<'a> {
    pub fn validate(cursor: &BoardCursor, ancestry: &'a BoardAncestry) -> Self {
        let (baseline_candidates, baseline_mismatched) =
            validate_head_refs(&cursor.baseline_heads, ancestry);
        let baseline = CoveredHeads::validated(
            ancestry,
            baseline_candidates
                .into_iter()
                .filter(|&id| !baseline_mismatched.excludes(ancestry, id)),
        );

        let mut threads = BTreeMap::<EventId, CoveredHeads<'a>>::new();
        let mut shared = BTreeMap::new();
        let mut spare_entries = ancestry.chain_count();
        let mut thread_mismatched = BTreeMap::new();
        for (&thread_uid, tc) in &cursor.threads {
            let (mut candidates, mismatched) = validate_head_refs(&tc.heads, ancestry);
            candidates.retain(|&id| {
                !baseline_mismatched.excludes(ancestry, id) && !mismatched.excludes(ancestry, id)
            });
            if !candidates.is_empty() {
                let heads = if candidates.len() <= DIRECT_FRONTIER_LIMIT {
                    CoveredHeads::validated(ancestry, candidates.into_iter())
                } else if let Some(existing) =
                    shared.get(&candidates).and_then(|tid| threads.get(tid))
                {
                    existing.clone()
                } else {
                    let mut heads = CoveredHeads::validated(ancestry, candidates.iter().copied());
                    heads.limit_retention(&mut spare_entries);
                    shared.insert(candidates, thread_uid);
                    heads
                };
                threads.insert(thread_uid, heads);
            }
            if !mismatched.0.is_empty() {
                thread_mismatched.insert(thread_uid, mismatched);
            }
        }

        Self {
            baseline,
            threads,
            thread_mismatched,
            unassigned_overflow_invalidated: false,
            retracted_overflow_invalidated: BTreeSet::new(),
            unknown_overflow_invalidated: BTreeSet::new(),
        }
    }

    pub fn validate_with_projection(cursor: &BoardCursor, projection: &'a BoardProjection) -> Self {
        Self::validate_with_flaws(cursor, &FlawIndex::new(projection))
    }

    pub(super) fn validate_with_flaws(cursor: &BoardCursor, flaws: &FlawIndex<'a>) -> Self {
        let projection = flaws.projection;
        let mut cov = Self::validate(cursor, projection.ancestry());
        if let Some(expected) = cursor.unassigned_unknown_overflow_digest
            && flaws.digest_unassigned(&cov) != expected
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
                    flaws.digest_thread_unknowns(&cov, thread_uid, caller) != expected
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

    pub(super) fn thread_only_filter(&self) -> impl Fn(&EventId) -> bool {
        let ancestry = self.baseline.ancestry;
        let clock = LazyCell::new(|| {
            inclusive_clock(
                ancestry,
                self.threads
                    .values()
                    .flat_map(|heads| heads.ids.iter().copied()),
            )
        });
        move |&id| {
            !self.baseline.covers(id)
                && ancestry
                    .get(id)
                    .is_some_and(|node| clock.reaches_node(ancestry, node))
        }
    }

    pub fn baseline_heads(&self) -> &[EventId] {
        &self.baseline.ids
    }

    pub fn thread_heads(&self, thread_uid: EventId) -> &[EventId] {
        self.threads
            .get(&thread_uid)
            .map_or(&[], |h| h.ids.as_slice())
    }

    pub fn covers_by_baseline(&self, thread_uid: EventId, event_id: EventId) -> bool {
        if !self.baseline.covers(event_id) {
            return false;
        }
        let Some(bad) = self.thread_mismatched.get(&thread_uid) else {
            return true;
        };
        let ancestry = self.baseline.ancestry;
        self.baseline
            .ids
            .iter()
            .any(|&head| ancestry.reaches_or_eq(head, event_id) && !bad.excludes(ancestry, head))
    }

    fn covers_by_thread(&self, thread_uid: EventId, event_id: EventId) -> bool {
        self.threads
            .get(&thread_uid)
            .is_some_and(|heads| heads.covers(event_id))
    }

    pub fn covers_by_thread_only(&self, thread_uid: EventId, event_id: EventId) -> bool {
        !self.covers_by_baseline(thread_uid, event_id)
            && self.covers_by_thread(thread_uid, event_id)
    }

    pub fn covers(&self, thread_uid: EventId, event_id: EventId) -> bool {
        self.covers_by_baseline(thread_uid, event_id) || self.covers_by_thread(thread_uid, event_id)
    }
}

fn validate_head_refs(heads: &[HeadRef], ancestry: &BoardAncestry) -> (Vec<EventId>, Mismatches) {
    let mut valid = Vec::new();
    let mut mismatched = Mismatches::default();
    for head in heads {
        if let Some(actual) = ancestry.get(head.id) {
            if actual.ancestry_digest == head.ancestry_digest {
                valid.push(head.id);
            } else {
                mismatched.record(actual);
            }
            continue;
        }
        // Head absent from ancestry (e.g. foreign fork trimmed it): degrade only to deps
        // whose current ancestry_digest matches the stored dep ancestry_digest.
        for dep in &head.deps {
            if let Some(actual) = ancestry.get(dep.id) {
                if actual.ancestry_digest == dep.ancestry_digest {
                    valid.push(dep.id);
                } else {
                    mismatched.record(actual);
                }
            }
        }
    }
    (valid, mismatched)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::board::cursor::tests::{actor, encode, id_at, open_ev};
    use crate::board::cursor::{BoardCaller, baseline::head_refs_from_ids};
    use crate::board::journal::BoardJournal;
    use crate::id::ReplicaId;

    fn open(journal: &mut BoardJournal, index: u32, deps: Vec<EventId>) -> EventId {
        let replica = ReplicaId::from_u32(index);
        let id = id_at(1_750_000_000_000 + u64::from(index), 0);
        journal.add_segment(
            &encode(&open_ev(id, replica, deps, actor("bob"), "ops", "root")),
            replica,
            "seg",
        );
        id
    }

    #[test]
    fn repeated_thread_frontiers_share_wide_ancestry_bases() {
        let mut journal = BoardJournal::new();
        let roots: Vec<_> = (0..256)
            .map(|i| open(&mut journal, i, Vec::new()))
            .collect();
        let heads: Vec<_> = (0..12)
            .map(|i| open(&mut journal, 256 + i, roots[i as usize..240].to_vec()))
            .collect();
        let narrow: Vec<_> = (0..12)
            .map(|i| open(&mut journal, 268 + i, vec![roots[i as usize]]))
            .collect();
        let projection = journal.replay();
        let ancestry = projection.ancestry();
        let mut cursor = BoardCursor::empty(&BoardCaller::by_handle("carol").unwrap(), 0);
        for &thread in &roots[..12] {
            cursor.threads.entry(thread).or_default().heads = heads
                .iter()
                .chain([&roots[0], &heads[0]])
                .map(|&id| HeadRef {
                    id,
                    deps: Vec::new(),
                    ancestry_digest: ancestry.ancestry_digest(id).unwrap(),
                })
                .collect();
        }
        let narrow_thread = roots[12];
        cursor.threads.entry(narrow_thread).or_default().heads =
            head_refs_from_ids(ancestry, &narrow);

        let variants = &roots[13..25];
        for (idx, &thread) in variants.iter().enumerate() {
            let mut subset = heads.clone();
            subset.remove(idx);
            cursor.threads.entry(thread).or_default().heads = head_refs_from_ids(ancestry, &subset);
        }
        let coverage = ValidatedCoverage::validate(&cursor, ancestry);
        let indexed = coverage.threads[&narrow_thread].clock.as_deref().unwrap();
        assert!(indexed.overlay_len() > narrow.len());
        let shared = coverage.threads[&roots[0]].clock.as_ref().unwrap();
        for &thread in &roots[..12] {
            assert_eq!(coverage.thread_heads(thread), heads);
            let clock = coverage.threads[&thread].clock.as_ref().unwrap();
            assert!(Arc::ptr_eq(clock, shared));
        }
        assert!(coverage.threads[&variants[0]].clock.is_some());
        assert!(coverage.threads[&variants[11]].clock.is_none());
        for id in ancestry.placed_ids() {
            for thread in [roots[0], variants[0], variants[11]] {
                let expected = coverage
                    .thread_heads(thread)
                    .iter()
                    .any(|&head| ancestry.reaches_or_eq(head, id));
                assert_eq!(coverage.covers(thread, id), expected);
            }
        }
    }

    #[test]
    fn overflow_invalidation_distinguishes_threads_that_share_a_clock() {
        use crate::board::Digest128;

        let mut journal = BoardJournal::new();
        let first = open(&mut journal, 0, Vec::new());
        let second = open(&mut journal, 1, Vec::new());
        let replica = ReplicaId::from_u32(2);
        let flaw = id_at(1_750_000_000_002, 0);
        let raw = format!(
            r#"{{"v":2,"id":"{flaw}","replica":"{replica}","deps":[],"actor":{{"name":"bob"}},"op":"future","target":null,"data":{{}}}}
"#
        );
        journal.add_segment(raw.as_bytes(), replica, "seg");
        let heads: Vec<_> = (3..15)
            .map(|i| open(&mut journal, i, vec![first, second, flaw]))
            .collect();
        let projection = journal.replay();
        let ancestry = projection.ancestry();
        let mut cursor = BoardCursor::empty(&BoardCaller::by_handle("carol").unwrap(), 0);
        for thread in [first, second] {
            cursor.threads.entry(thread).or_default().heads = head_refs_from_ids(ancestry, &heads);
        }
        let shared = ValidatedCoverage::validate(&cursor, ancestry);
        assert!(Arc::ptr_eq(
            shared.threads[&first].clock.as_ref().unwrap(),
            shared.threads[&second].clock.as_ref().unwrap(),
        ));
        cursor.unassigned_unknown_overflow_digest =
            Some(crate::board::cursor::baseline::digest_sorted_ids(
                b"beadroll-board-unassigned-unknown-v1",
                &[flaw],
            ));
        cursor
            .threads
            .get_mut(&first)
            .unwrap()
            .unknown_overflow_digest = Some(Digest128::ZERO);
        let local = ValidatedCoverage::validate_with_projection(&cursor, &projection);
        assert_eq!(local.unknown_overflow_invalidated, BTreeSet::from([first]));
        assert!(local.thread_heads(first).is_empty());
        assert_eq!(local.thread_heads(second), heads);
        assert!(!local.covers(first, flaw));
        assert!(local.covers(second, flaw));
        assert!(local.thread_only_filter()(&flaw));

        cursor.unassigned_unknown_overflow_digest = Some(Digest128::ZERO);
        let global = ValidatedCoverage::validate_with_projection(&cursor, &projection);
        assert!(global.unassigned_overflow_invalidated);
        assert!(global.thread_heads(first).is_empty());
        assert!(global.thread_heads(second).is_empty());
        let any_thread = global.thread_only_filter();
        assert!(!ancestry.placed_ids().any(|id| any_thread(&id)));
    }

    #[test]
    fn many_distinct_seventeen_entry_bases_are_indexed_before_filtering_the_tips() {
        let mut journal = BoardJournal::new();
        let roots: Vec<_> = (0..64 * 17)
            .map(|i| open(&mut journal, i, Vec::new()))
            .collect();
        let tips: Vec<_> = (64 * 17..)
            .zip(roots.as_chunks::<17>().0)
            .map(|(i, parents)| open(&mut journal, i, parents.to_vec()))
            .collect();
        let projection = journal.replay();
        let ancestry = projection.ancestry();
        for &tip in &tips {
            assert_eq!(
                ancestry.clock_view(ancestry.get(tip).unwrap()).base.len(),
                17
            );
        }
        let thread = roots[0];
        let mut cursor = BoardCursor::empty(&BoardCaller::by_handle("carol").unwrap(), 0);
        cursor.threads.entry(thread).or_default().heads = head_refs_from_ids(ancestry, &tips);
        let coverage = ValidatedCoverage::validate(&cursor, ancestry);
        assert_eq!(coverage.thread_heads(thread), tips);
        let clock = coverage.threads[&thread].clock.as_deref().unwrap();
        assert_eq!(clock.overlay_len(), roots.len());
        for id in ancestry.placed_ids() {
            assert!(coverage.covers(thread, id));
        }
    }
}
