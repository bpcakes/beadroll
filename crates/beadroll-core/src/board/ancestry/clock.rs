use std::collections::{BTreeMap, BTreeSet};

use super::{BoardAncestry, BoardChainId, BoardSetId, PlacedEvent};
use crate::id::{EventId, ReplicaId};

pub(crate) const MAX_PATCH_LEN: usize = 16;
pub(crate) const PATCH_MIN_BASE_LEN: usize = 16;
const LAZY_PAST_BASE_LIMIT: usize = 8;

#[derive(Clone, Copy)]
pub(crate) struct BaseView<'a> {
    pub(crate) chains: &'a [BoardChainId],
    pub(crate) positions: &'a [u32],
}

impl<'a> BaseView<'a> {
    pub(crate) const EMPTY: Self = Self {
        chains: &[],
        positions: &[],
    };

    pub(crate) fn len(self) -> usize {
        self.chains.len()
    }

    pub(crate) fn reached(self, chain: BoardChainId) -> Option<u32> {
        let idx = self.chains.binary_search(&chain).ok()?;
        self.positions.get(idx).copied()
    }

    pub(crate) fn entries(self) -> impl Iterator<Item = (BoardChainId, u32)> + 'a {
        self.chains
            .iter()
            .copied()
            .zip(self.positions.iter().copied())
    }
}

#[derive(Clone, Copy)]
pub(crate) struct ClockView<'a> {
    pub(crate) base: BaseView<'a>,
    pub(crate) patch_chains: &'a [BoardChainId],
    pub(crate) patch_positions: &'a [u32],
    pub(crate) own_chain: BoardChainId,
}

impl<'a> ClockView<'a> {
    pub(crate) fn reached(self, chain: BoardChainId) -> Option<u32> {
        if chain == self.own_chain {
            return None;
        }
        if let Ok(idx) = self.patch_chains.binary_search(&chain) {
            return self.patch_positions.get(idx).copied();
        }
        self.base.reached(chain)
    }

    pub(crate) fn patch_entries(self) -> impl Iterator<Item = (BoardChainId, u32)> + 'a {
        self.patch_chains
            .iter()
            .copied()
            .zip(self.patch_positions.iter().copied())
    }

    pub(crate) fn entries(self) -> ClockEntries<'a> {
        ClockEntries {
            base_chains: self.base.chains,
            base_positions: self.base.positions,
            base_idx: 0,
            patch_chains: self.patch_chains,
            patch_positions: self.patch_positions,
            patch_idx: 0,
            own_chain: self.own_chain,
        }
    }
}

pub(crate) struct ClockEntries<'a> {
    base_chains: &'a [BoardChainId],
    base_positions: &'a [u32],
    base_idx: usize,
    patch_chains: &'a [BoardChainId],
    patch_positions: &'a [u32],
    patch_idx: usize,
    own_chain: BoardChainId,
}

impl Iterator for ClockEntries<'_> {
    type Item = (BoardChainId, u32);

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            let b = self
                .base_chains
                .get(self.base_idx)
                .copied()
                .zip(self.base_positions.get(self.base_idx).copied());
            let p = self
                .patch_chains
                .get(self.patch_idx)
                .copied()
                .zip(self.patch_positions.get(self.patch_idx).copied());
            let next = match (b, p) {
                (Some((bc, bp)), Some((pc, pp))) if bc == pc => {
                    self.base_idx += 1;
                    self.patch_idx += 1;
                    (bc, bp.max(pp))
                }
                (Some((bc, bp)), Some((pc, _))) if bc < pc => {
                    self.base_idx += 1;
                    (bc, bp)
                }
                (_, Some((pc, pp))) => {
                    self.patch_idx += 1;
                    (pc, pp)
                }
                (Some((bc, bp)), None) => {
                    self.base_idx += 1;
                    (bc, bp)
                }
                (None, None) => return None,
            };
            if next.0 != self.own_chain {
                return Some(next);
            }
        }
    }
}

#[derive(Clone, Debug)]
enum BaseCover {
    Lazy(Vec<(BoardSetId, usize)>),
    Flattened(BTreeSet<(BoardSetId, usize)>),
}

impl Default for BaseCover {
    fn default() -> Self {
        Self::Lazy(Vec::new())
    }
}

/// Lazy strict-past coverage clock that retains up to `LAZY_PAST_BASE_LIMIT` deduplicated
/// shared base references without duplicating their entries, flattening into `overlay`
/// once more than `LAZY_PAST_BASE_LIMIT` distinct bases contribute while preserving base
/// deduplication so each distinct base is traversed at most once.
#[derive(Clone, Debug, Default)]
pub(crate) struct StrictPastClock {
    bases: BaseCover,
    overlay: BTreeMap<BoardChainId, u32>,
}

impl StrictPastClock {
    pub(crate) fn raise_overlay(&mut self, chain: BoardChainId, pos: u32) {
        self.overlay
            .entry(chain)
            .and_modify(|slot| *slot = (*slot).max(pos))
            .or_insert(pos);
    }

    pub(crate) fn add_base(&mut self, ancestry: &BoardAncestry, base_ref: (BoardSetId, usize)) {
        let view = ancestry.base_view(base_ref.0, base_ref.1);
        if view.len() == 0 {
            return;
        }
        match &mut self.bases {
            BaseCover::Flattened(seen) => {
                if seen.insert(base_ref) {
                    for (chain, pos) in view.entries() {
                        self.raise_overlay(chain, pos);
                    }
                }
            }
            BaseCover::Lazy(list) => {
                if list.contains(&base_ref) {
                    return;
                }
                if list.len() < LAZY_PAST_BASE_LIMIT {
                    list.push(base_ref);
                    return;
                }
                let mut seen: BTreeSet<(BoardSetId, usize)> = list.drain(..).collect();
                seen.insert(base_ref);
                let to_drain: Vec<(BoardSetId, usize)> = seen.iter().copied().collect();
                self.bases = BaseCover::Flattened(seen);
                for (set_id, start) in to_drain {
                    for (chain, pos) in ancestry.base_view(set_id, start).entries() {
                        self.raise_overlay(chain, pos);
                    }
                }
            }
        }
    }

    pub(crate) fn reaches_chain_pos(
        &self,
        ancestry: &BoardAncestry,
        chain: BoardChainId,
        pos: u32,
    ) -> bool {
        if self.overlay.get(&chain).is_some_and(|&seen| seen >= pos) {
            return true;
        }
        let BaseCover::Lazy(list) = &self.bases else {
            return false;
        };
        list.iter().any(|&(set_id, start)| {
            ancestry
                .base_view(set_id, start)
                .reached(chain)
                .is_some_and(|seen| seen >= pos)
        })
    }

    pub(crate) fn reaches_node(&self, ancestry: &BoardAncestry, node: &PlacedEvent) -> bool {
        self.reaches_chain_pos(ancestry, node.chain, node.pos)
    }

    pub(crate) fn add_inclusive(&mut self, ancestry: &BoardAncestry, id: EventId) {
        let Some(node) = ancestry.get(id) else {
            return;
        };
        self.raise_overlay(node.chain, node.pos);
        let view = ancestry.clock_view(node);
        for (chain, pos) in view.patch_entries() {
            self.raise_overlay(chain, pos);
        }
        self.add_base(ancestry, (node.clock_set, node.clock_start));
    }

    pub(crate) fn merge_from(&mut self, ancestry: &BoardAncestry, other: &Self) {
        for (&chain, &pos) in &other.overlay {
            self.raise_overlay(chain, pos);
        }
        if let BaseCover::Lazy(list) = &other.bases {
            for &base_ref in list {
                self.add_base(ancestry, base_ref);
            }
        }
    }

    pub(crate) fn union_with(&self, ancestry: &BoardAncestry, other: &Self) -> Self {
        let mut merged = self.clone();
        merged.merge_from(ancestry, other);
        merged
    }
}

#[derive(Clone)]
pub(super) struct CachedJoin {
    pub(super) base_ref: (BoardSetId, usize),
    pub(super) patch: Box<[(BoardChainId, u32)]>,
    pub(super) stored_patch: Option<(usize, u16)>,
}

#[derive(Default)]
pub(super) struct ChainBook {
    pub(super) last_chain: BTreeMap<ReplicaId, BoardChainId>,
    pub(super) chain_owners: Vec<Option<ReplicaId>>,
    pub(super) full_bases: BTreeMap<u64, Vec<(BoardSetId, usize)>>,
    pub(super) join_cache: BTreeMap<Box<[EventId]>, CachedJoin>,
}

pub(crate) type DecodeJoinReps = BTreeMap<(BoardSetId, usize), EventId>;

#[derive(Default)]
pub(crate) struct ClockScratch {
    pub(crate) clock: Vec<(BoardChainId, u32)>,
    pub(crate) patch: Vec<(BoardChainId, u32)>,
    pub(crate) spare: Vec<(BoardChainId, u32)>,
    pub(super) chains: ChainBook,
    pub(crate) decode_join_cache: BTreeMap<Box<[EventId]>, DecodeJoinReps>,
}

pub(crate) fn normalize_overlay(base: BaseView<'_>, patch: &mut Vec<(BoardChainId, u32)>) {
    patch.retain(|&(c, p)| base.reached(c).is_none_or(|bp| p > bp));
}

pub(crate) fn reached_layered(
    base: BaseView<'_>,
    overlay: &[(BoardChainId, u32)],
    chain: BoardChainId,
) -> Option<u32> {
    reached_in_clock(overlay, chain).max(base.reached(chain))
}

pub(crate) fn reached_in_clock(clock: &[(BoardChainId, u32)], chain: BoardChainId) -> Option<u32> {
    clock
        .binary_search_by_key(&chain, |(c, _)| *c)
        .ok()
        .and_then(|idx| clock.get(idx))
        .map(|(_, pos)| *pos)
}

pub(crate) fn merge_iter(
    clock: &mut Vec<(BoardChainId, u32)>,
    other: impl Iterator<Item = (BoardChainId, u32)>,
    spare: &mut Vec<(BoardChainId, u32)>,
) {
    spare.clear();
    let (mut mine, mut theirs) = (clock.iter().copied().peekable(), other.peekable());
    loop {
        let next = match (mine.peek(), theirs.peek()) {
            (Some(a), Some(b)) if a.0 == b.0 => {
                let entry = (a.0, a.1.max(b.1));
                mine.next();
                theirs.next();
                entry
            }
            (Some(a), Some(b)) if a.0 < b.0 => {
                let entry = *a;
                mine.next();
                entry
            }
            (_, Some(b)) => {
                let entry = *b;
                theirs.next();
                entry
            }
            (Some(a), None) => {
                let entry = *a;
                mine.next();
                entry
            }
            (None, None) => break,
        };
        spare.push(next);
    }
    std::mem::swap(clock, spare);
}

pub(crate) fn raise_clock(clock: &mut Vec<(BoardChainId, u32)>, chain: BoardChainId, pos: u32) {
    match clock.binary_search_by_key(&chain, |(c, _)| *c) {
        Ok(idx) => {
            if let Some(slot) = clock.get_mut(idx) {
                slot.1 = slot.1.max(pos);
            }
        }
        Err(idx) => clock.insert(idx, (chain, pos)),
    }
}

pub(super) fn hash_clock_slice(clock: &[(BoardChainId, u32)]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for &(chain, pos) in clock {
        hash ^= u64::from(chain.as_u32());
        hash = hash.wrapping_mul(0x0100_0000_01b3);
        hash ^= u64::from(pos);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}
