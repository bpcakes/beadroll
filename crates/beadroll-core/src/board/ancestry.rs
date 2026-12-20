mod clock;
mod place;
mod poset;

use std::collections::{BTreeMap, BTreeSet};

use indexmap::{IndexMap, IndexSet};
use sha2::{Digest as _, Sha256};

use super::digest::Digest128;
use crate::id::{EventId, ReplicaId};
use crate::order::position;
pub(crate) use clock::{
    BaseView, ClockScratch, ClockView, MAX_PATCH_LEN, PATCH_MIN_BASE_LEN, StrictPastClock,
    merge_iter, normalize_overlay, raise_clock, reached_in_clock, reached_layered, strip_chain,
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BoardChainId(u32);

impl BoardChainId {
    pub const fn from_raw(raw: u32) -> Self {
        Self(raw)
    }

    pub const fn as_u32(self) -> u32 {
        self.0
    }

    pub(crate) fn from_index(idx: usize) -> Self {
        Self(position(idx))
    }

    pub(crate) const fn index(self) -> usize {
        self.0 as usize
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct BoardSetId(u32);

impl BoardSetId {
    pub(crate) const fn from_raw(raw: u32) -> Self {
        Self(raw)
    }

    pub(crate) const fn as_u32(self) -> u32 {
        self.0
    }

    pub(crate) fn from_index(idx: usize) -> Self {
        Self(position(idx))
    }

    pub(crate) const fn index(self) -> usize {
        self.0 as usize
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlacedKind {
    Applied,
    Checkpoint,
    StandIn,
    Flaw { target: Option<EventId> },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlacedEvent {
    pub replica: Option<ReplicaId>,
    pub deps: Box<[EventId]>,
    pub chain: BoardChainId,
    pub pos: u32,
    pub(crate) clock_set: BoardSetId,
    pub(crate) clock_start: usize,
    pub(crate) patch_start: usize,
    pub(crate) patch_len: u16,
    pub ancestry_digest: Digest128,
    pub kind: PlacedKind,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BoardAncestry {
    pub(crate) events: IndexMap<EventId, PlacedEvent>,
    pub(crate) sets: IndexSet<Box<[BoardChainId]>>,
    pub(crate) positions: Vec<u32>,
    pub(crate) patch_chains: Vec<BoardChainId>,
    pub(crate) patch_positions: Vec<u32>,
    pub(crate) chain_lengths: Vec<u32>,
    pub(crate) placed_frontier: Vec<EventId>,
}

pub(crate) struct LayeredHints {
    dep_chains: Vec<BoardChainId>,
    same_base_patches: Vec<(usize, u16)>,
}

impl BoardAncestry {
    pub fn len(&self) -> usize {
        self.events.len()
    }

    pub fn is_empty(&self) -> bool {
        self.events.is_empty()
    }

    pub fn contains(&self, id: EventId) -> bool {
        self.events.contains_key(&id)
    }

    pub fn get(&self, id: EventId) -> Option<&PlacedEvent> {
        self.events.get(&id)
    }

    pub(crate) fn index_of(&self, id: EventId) -> Option<usize> {
        self.events.get_index_of(&id)
    }

    pub fn placed_ids(&self) -> impl Iterator<Item = EventId> + '_ {
        self.events.keys().copied()
    }

    pub fn placed_events(&self) -> impl Iterator<Item = (EventId, &PlacedEvent)> + '_ {
        self.events.iter().map(|(&id, ev)| (id, ev))
    }

    pub fn placed_frontier(&self) -> &[EventId] {
        &self.placed_frontier
    }

    pub fn ancestry_digest(&self, id: EventId) -> Option<Digest128> {
        self.events.get(&id).map(|ev| ev.ancestry_digest)
    }

    pub fn deps_of(&self, id: EventId) -> Option<&[EventId]> {
        self.events.get(&id).map(|ev| &ev.deps[..])
    }

    pub fn reaches(&self, descendant: EventId, ancestor: EventId) -> bool {
        if descendant == ancestor {
            return false;
        }
        let (Some(desc), Some(anc)) = (self.events.get(&descendant), self.events.get(&ancestor))
        else {
            return false;
        };
        if desc.chain == anc.chain {
            return desc.pos > anc.pos;
        }
        self.clock_view(desc)
            .reached(anc.chain)
            .is_some_and(|seen| seen >= anc.pos)
    }

    pub fn reaches_or_eq(&self, descendant: EventId, ancestor: EventId) -> bool {
        if descendant == ancestor {
            return self.events.contains_key(&descendant);
        }
        self.reaches(descendant, ancestor)
    }

    pub(crate) fn base_reaches_any_chain_pos(
        &self,
        base: BaseView<'_>,
        min_by_chain: &BTreeMap<BoardChainId, u32>,
    ) -> bool {
        if base.len() <= min_by_chain.len() {
            base.entries().any(|(chain, seen)| {
                min_by_chain
                    .get(&chain)
                    .is_some_and(|&min_pos| seen >= min_pos)
            })
        } else {
            min_by_chain
                .iter()
                .any(|(&chain, &min_pos)| base.reached(chain).is_some_and(|seen| seen >= min_pos))
        }
    }

    pub(crate) fn strict_past_clock(
        &self,
        tips: impl IntoIterator<Item = EventId>,
    ) -> StrictPastClock {
        let mut cover = StrictPastClock::default();
        for tip_id in tips {
            let Some(tip) = self.events.get(&tip_id) else {
                continue;
            };
            cover.raise_past_overlay(self, tip);
            cover.add_base(self, (tip.clock_set, tip.clock_start));
        }
        cover
    }

    pub fn poset_order(&self, nodes: &[EventId]) -> Vec<EventId> {
        poset::poset_order(self, nodes)
    }

    pub(crate) fn mark_flaw(&mut self, id: EventId, target: Option<EventId>) {
        if let Some(node) = self.events.get_mut(&id) {
            node.kind = PlacedKind::Flaw { target };
        }
    }

    pub(crate) fn base_view(&self, set: BoardSetId, start: usize) -> BaseView<'_> {
        let chains = self
            .sets
            .get_index(set.index())
            .map_or(&[][..], |slice| &slice[..]);
        let end = start.saturating_add(chains.len());
        match self.positions.get(start..end) {
            Some(positions) => BaseView { chains, positions },
            None => BaseView::EMPTY,
        }
    }

    pub(crate) fn clock_view(&self, node: &PlacedEvent) -> ClockView<'_> {
        let base = self.base_view(node.clock_set, node.clock_start);
        let patch_end = node.patch_start.saturating_add(usize::from(node.patch_len));
        let (patch_chains, patch_positions) = match (
            self.patch_chains.get(node.patch_start..patch_end),
            self.patch_positions.get(node.patch_start..patch_end),
        ) {
            (Some(chains), Some(positions)) => (chains, positions),
            _ => (&[][..], &[][..]),
        };
        ClockView {
            base,
            patch_chains,
            patch_positions,
            own_chain: node.chain,
        }
    }

    pub(crate) fn gather_full_clock(&self, deps: &[EventId], scratch: &mut ClockScratch) {
        scratch.clock.clear();
        let mut seen_bases: BTreeSet<(BoardSetId, usize)> = BTreeSet::new();
        for &dep_id in deps {
            let Some(dep) = self.events.get(&dep_id) else {
                continue;
            };
            let view = self.clock_view(dep);
            if seen_bases.insert((dep.clock_set, dep.clock_start)) {
                merge_iter(&mut scratch.clock, view.base.entries(), &mut scratch.spare);
            }
            if !view.patch_chains.is_empty() {
                merge_iter(&mut scratch.clock, view.patch_entries(), &mut scratch.spare);
            }
            raise_clock(&mut scratch.clock, dep.chain, dep.pos);
        }
    }

    pub(crate) fn gather_layered_patch(
        &self,
        deps: &[EventId],
        anchor_id: EventId,
        base_ref: (BoardSetId, usize),
        base: BaseView<'_>,
        scratch: &mut ClockScratch,
        mut hints: Option<&mut LayeredHints>,
    ) -> Option<()> {
        scratch.patch.clear();
        for &dep_id in deps {
            let Some(dep) = self.events.get(&dep_id) else {
                continue;
            };
            if let Some(hints) = &mut hints {
                hints.dep_chains.push(dep.chain);
            }
            if dep_id != anchor_id && self.reaches(anchor_id, dep_id) {
                continue;
            }
            let view = self.clock_view(dep);
            if (dep.clock_set, dep.clock_start) == base_ref {
                if dep.patch_len > 0 {
                    if let Some(hints) = &mut hints {
                        hints
                            .same_base_patches
                            .push((dep.patch_start, dep.patch_len));
                    }
                    merge_iter(&mut scratch.patch, view.patch_entries(), &mut scratch.spare);
                    if scratch.patch.len() > MAX_PATCH_LEN + 1 {
                        return None;
                    }
                }
            } else {
                for (chain, pos) in view.entries() {
                    scratch.raise_above_base(base, chain, pos)?;
                }
            }
            scratch.raise_above_base(base, dep.chain, dep.pos)?;
        }
        Some(())
    }

    pub(crate) fn expected_frontier(&self) -> Vec<EventId> {
        let count = self.events.len();
        let mut has_dependent = vec![false; count];
        for node in self.events.values() {
            for dep in &node.deps {
                if let Some(idx) = self.events.get_index_of(dep)
                    && let Some(slot) = has_dependent.get_mut(idx)
                {
                    *slot = true;
                }
            }
        }
        let mut frontier: Vec<EventId> = self
            .events
            .keys()
            .enumerate()
            .filter_map(|(idx, &id)| (!has_dependent[idx]).then_some(id))
            .collect();
        frontier.sort_unstable();
        frontier
    }

    pub(crate) fn finalize_frontier(&mut self) {
        self.placed_frontier = self.expected_frontier();
    }

    pub(crate) fn compute_history_digest(&self, sorted_pending: &[EventId]) -> Digest128 {
        let mut hasher = Sha256::new();
        hasher.update(b"beadroll-board-history-v2");
        hasher.update((self.placed_frontier.len() as u64).to_be_bytes());
        for &id in &self.placed_frontier {
            hasher.update(id.as_u128().to_be_bytes());
            if let Some(node) = self.events.get(&id) {
                hasher.update(node.ancestry_digest.as_bytes());
            }
        }
        hasher.update((sorted_pending.len() as u64).to_be_bytes());
        for &id in sorted_pending {
            hasher.update(id.as_u128().to_be_bytes());
        }
        let full = hasher.finalize();
        let mut truncated = [0u8; 16];
        truncated.copy_from_slice(&full[..16]);
        Digest128::from_bytes(truncated)
    }

    pub(crate) fn chain_count(&self) -> usize {
        self.chain_lengths.len()
    }

    #[cfg(test)]
    pub(crate) fn positions_len(&self) -> usize {
        self.positions.len()
    }

    #[cfg(test)]
    pub(crate) fn patch_len_total(&self) -> usize {
        self.patch_chains.len()
    }
}

pub(crate) const DIRECT_FRONTIER_LIMIT: usize = 8;

pub fn maximal_ids(
    ancestry: &BoardAncestry,
    ids: impl IntoIterator<Item = EventId>,
) -> Vec<EventId> {
    maximal_ids_with_clock(ancestry, ids).0
}

pub(crate) fn maximal_ids_with_clock(
    ancestry: &BoardAncestry,
    ids: impl IntoIterator<Item = EventId>,
) -> (Vec<EventId>, Option<StrictPastClock>) {
    let mut unique: Vec<EventId> = ids
        .into_iter()
        .filter(|id| ancestry.contains(*id))
        .collect();
    unique.sort_unstable();
    unique.dedup();
    if unique.len() <= 1 {
        return (unique, None);
    }
    if unique.len() <= DIRECT_FRONTIER_LIMIT {
        let mut out = Vec::with_capacity(unique.len());
        for &id in &unique {
            if !unique.iter().any(|&other| ancestry.reaches(other, id)) {
                out.push(id);
            }
        }
        return (out, None);
    }
    let cover = ancestry.strict_past_clock(unique.iter().copied());
    unique.retain(|&id| {
        ancestry
            .get(id)
            .is_some_and(|node| !cover.reaches_node(ancestry, node))
    });
    (unique, Some(cover))
}
