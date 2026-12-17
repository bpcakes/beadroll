mod clock;

use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap};

use indexmap::{IndexMap, IndexSet};
use sha2::{Digest as _, Sha256};

use super::digest::{Digest128, StandInFlag, compute_ancestry_digest};
use crate::id::{EventId, ReplicaId};
use crate::order::position;
pub(crate) use clock::{ClockScratch, ClockView, reached_in_clock};
use clock::{connect_latest_reached, merge_clock, raise_clock};

const POSITIONS_GROWTH: usize = 1 << 12;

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

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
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
    pub ancestry_digest: Digest128,
    pub kind: PlacedKind,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BoardAncestry {
    pub(crate) events: IndexMap<EventId, PlacedEvent>,
    pub(crate) sets: IndexSet<Box<[BoardChainId]>>,
    pub(crate) positions: Vec<u32>,
    pub(crate) chain_lengths: Vec<u32>,
    pub(crate) placed_frontier: Vec<EventId>,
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

    pub(crate) fn reaches_any_chain_pos(
        &self,
        descendant: EventId,
        min_by_chain: &BTreeMap<BoardChainId, u32>,
    ) -> bool {
        let Some(desc) = self.events.get(&descendant) else {
            return false;
        };
        if min_by_chain
            .get(&desc.chain)
            .is_some_and(|&min_pos| desc.pos > min_pos)
        {
            return true;
        }
        let view = self.clock_view(desc);
        if view.chains.len() <= min_by_chain.len() {
            view.entries().any(|(chain, seen)| {
                min_by_chain
                    .get(&chain)
                    .is_some_and(|&min_pos| seen >= min_pos)
            })
        } else {
            min_by_chain
                .iter()
                .any(|(&chain, &min_pos)| view.reached(chain).is_some_and(|seen| seen >= min_pos))
        }
    }

    pub fn poset_order(&self, nodes: &[EventId]) -> Vec<EventId> {
        let mut indexed: Vec<(usize, EventId)> = nodes
            .iter()
            .filter_map(|&id| self.events.get_index_of(&id).map(|topo| (topo, id)))
            .collect();
        indexed.sort_unstable_by_key(|&(topo, id)| (topo, id));
        indexed.dedup_by_key(|(_, id)| *id);
        let count = indexed.len();
        if count <= 1 {
            return indexed.into_iter().map(|(_, id)| id).collect();
        }

        // Sparse chain-cover reduction: every chain is a causal path, so connecting
        // each node to the latest reached node on each chain preserves the exact
        // transitive poset with at most min(|clock|, |chains|) in-edges per node.
        let mut by_chain: BTreeMap<BoardChainId, Vec<(u32, usize)>> = BTreeMap::new();
        for (idx, &(_, id)) in indexed.iter().enumerate() {
            if let Some(node) = self.events.get(&id) {
                by_chain
                    .entry(node.chain)
                    .or_default()
                    .push((node.pos, idx));
            }
        }

        let mut in_deg = vec![0usize; count];
        let mut out: Vec<Vec<usize>> = vec![Vec::new(); count];
        for (v_idx, &(_, v_id)) in indexed.iter().enumerate() {
            let Some(v_node) = self.events.get(&v_id) else {
                continue;
            };
            if v_node.pos > 0
                && let Some(list) = by_chain.get(&v_node.chain)
            {
                connect_latest_reached(list, v_node.pos - 1, v_idx, &mut out, &mut in_deg);
            }
            let view = self.clock_view(v_node);
            if view.chains.len() <= by_chain.len() {
                for (chain, seen_pos) in view.entries() {
                    if let Some(list) = by_chain.get(&chain) {
                        connect_latest_reached(list, seen_pos, v_idx, &mut out, &mut in_deg);
                    }
                }
            } else {
                for (&chain, list) in &by_chain {
                    if let Some(seen_pos) = view.reached(chain) {
                        connect_latest_reached(list, seen_pos, v_idx, &mut out, &mut in_deg);
                    }
                }
            }
        }

        let mut ready: BinaryHeap<Reverse<(EventId, usize)>> = BinaryHeap::new();
        for (idx, &deg) in in_deg.iter().enumerate() {
            if deg == 0 {
                ready.push(Reverse((indexed[idx].1, idx)));
            }
        }

        let mut ordered = Vec::with_capacity(count);
        while let Some(Reverse((id, idx))) = ready.pop() {
            ordered.push(id);
            for &child in &out[idx] {
                in_deg[child] = in_deg[child].saturating_sub(1);
                if in_deg[child] == 0 {
                    ready.push(Reverse((indexed[child].1, child)));
                }
            }
        }
        ordered
    }

    pub(crate) fn mark_flaw(&mut self, id: EventId, target: Option<EventId>) {
        if let Some(node) = self.events.get_mut(&id) {
            node.kind = PlacedKind::Flaw { target };
        }
    }

    pub(crate) fn gather_full_clock(&self, deps: &[EventId], scratch: &mut ClockScratch) {
        scratch.clock.clear();
        for &dep_id in deps {
            let Some(dep) = self.events.get(&dep_id) else {
                continue;
            };
            let dep_view = self.clock_view(dep);
            merge_clock(&mut scratch.clock, dep_view, &mut scratch.spare);
            raise_clock(&mut scratch.clock, dep.chain, dep.pos);
        }
    }

    pub(crate) fn place_event(
        &mut self,
        id: EventId,
        replica: Option<ReplicaId>,
        deps: Box<[EventId]>,
        content_digest: [u8; 32],
        kind: PlacedKind,
        scratch: &mut ClockScratch,
    ) {
        scratch.clock.clear();
        let mut dep_digests = Vec::with_capacity(deps.len());
        let mut dep_clocks = Vec::with_capacity(deps.len());
        for &dep_id in &deps {
            let Some(dep) = self.events.get(&dep_id) else {
                continue;
            };
            dep_digests.push(dep.ancestry_digest);
            dep_clocks.push((dep.clock_set, dep.clock_start));
            let dep_view = self.clock_view(dep);
            merge_clock(&mut scratch.clock, dep_view, &mut scratch.spare);
            raise_clock(&mut scratch.clock, dep.chain, dep.pos);
        }
        dep_digests.sort_unstable();

        let stand_in_flag = if kind == PlacedKind::StandIn {
            StandInFlag::StandIn
        } else {
            StandInFlag::Normal
        };
        let ancestry_digest = compute_ancestry_digest(&content_digest, &dep_digests, stand_in_flag);

        let (chain, pos) = self.assign_chain(
            &scratch.clock,
            replica,
            &mut scratch.last_chain,
            &mut scratch.chain_owners,
        );
        // Strip own chain so linear runs along a chain share their predecessor's exact
        // off-chain clock slice without duplicating positions.
        if let Ok(idx) = scratch.clock.binary_search_by_key(&chain, |(c, _)| *c) {
            scratch.clock.remove(idx);
        }
        let (clock_set, clock_start) = self.store_clock(&scratch.clock, &dep_clocks);

        self.events.insert(
            id,
            PlacedEvent {
                replica,
                deps,
                chain,
                pos,
                clock_set,
                clock_start,
                ancestry_digest,
                kind,
            },
        );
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

    pub(crate) fn clock_view(&self, node: &PlacedEvent) -> ClockView<'_> {
        let chains = self
            .sets
            .get_index(node.clock_set.index())
            .map_or(&[][..], |slice| &slice[..]);
        let end = node.clock_start.saturating_add(chains.len());
        match self.positions.get(node.clock_start..end) {
            Some(positions) => ClockView { chains, positions },
            None => ClockView {
                chains: &[],
                positions: &[],
            },
        }
    }

    fn store_clock(
        &mut self,
        clock: &[(BoardChainId, u32)],
        dep_clocks: &[(BoardSetId, usize)],
    ) -> (BoardSetId, usize) {
        if clock.is_empty() {
            let (idx, _) = self.sets.insert_full(Box::new([]));
            return (BoardSetId::from_index(idx), 0);
        }
        for &(set_id, start) in dep_clocks {
            let Some(chains) = self.sets.get_index(set_id.index()) else {
                continue;
            };
            let end = start.saturating_add(chains.len());
            let Some(positions) = self.positions.get(start..end) else {
                continue;
            };
            if chains
                .iter()
                .copied()
                .zip(positions.iter().copied())
                .eq(clock.iter().copied())
            {
                return (set_id, start);
            }
        }
        let chains_iter = clock.iter().map(|(c, _)| *c);
        let reused_set = dep_clocks.iter().map(|&(set_id, _)| set_id).find(|set_id| {
            self.sets
                .get_index(set_id.index())
                .is_some_and(|existing| existing.iter().copied().eq(chains_iter.clone()))
        });
        let set_id = reused_set.unwrap_or_else(|| {
            let boxed: Box<[BoardChainId]> = chains_iter.collect();
            BoardSetId::from_index(self.sets.insert_full(boxed).0)
        });
        let start = self.positions.len();
        if self.positions.capacity() - start < clock.len() {
            let more = clock.len().max(start / 8).max(POSITIONS_GROWTH);
            self.positions.reserve_exact(more);
        }
        self.positions.extend(clock.iter().map(|(_, pos)| *pos));
        (set_id, start)
    }

    fn assign_chain(
        &mut self,
        clock: &[(BoardChainId, u32)],
        replica: Option<ReplicaId>,
        last_chain: &mut BTreeMap<ReplicaId, BoardChainId>,
        chain_owners: &mut Vec<Option<ReplicaId>>,
    ) -> (BoardChainId, u32) {
        if let Some(rep) = replica {
            let reusable = last_chain
                .get(&rep)
                .copied()
                .filter(|&c| self.extends(clock, c))
                .or_else(|| {
                    clock.iter().map(|&(c, _)| c).find(|&c| {
                        chain_owners.get(c.index()) == Some(&Some(rep)) && self.extends(clock, c)
                    })
                })
                .or_else(|| {
                    clock.iter().map(|&(c, _)| c).find(|&c| {
                        chain_owners.get(c.index()).is_some_and(Option::is_some)
                            && self.extends(clock, c)
                    })
                });
            if let Some(chain) = reusable
                && let Some(length) = self.chain_lengths.get_mut(chain.index())
            {
                let pos = *length;
                *length = length.saturating_add(1);
                last_chain.insert(rep, chain);
                return (chain, pos);
            }
        }
        let chain = BoardChainId::from_index(self.chain_lengths.len());
        self.chain_lengths.push(1);
        chain_owners.push(replica);
        if let Some(rep) = replica {
            last_chain.insert(rep, chain);
        }
        (chain, 0)
    }

    fn extends(&self, clock: &[(BoardChainId, u32)], chain: BoardChainId) -> bool {
        let len = self.chain_lengths.get(chain.index()).copied().unwrap_or(0);
        len > 0 && reached_in_clock(clock, chain) == Some(len - 1)
    }

    #[cfg(test)]
    pub(crate) fn chain_count(&self) -> usize {
        self.chain_lengths.len()
    }

    #[cfg(test)]
    pub(crate) fn positions_len(&self) -> usize {
        self.positions.len()
    }
}
