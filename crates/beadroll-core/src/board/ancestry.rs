use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap};

use indexmap::{IndexMap, IndexSet};
use sha2::{Digest as _, Sha256};

use super::digest::{Digest128, StandInFlag, compute_ancestry_digest};
use crate::id::{EventId, ReplicaId};
use crate::order::position;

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

#[derive(Clone, Copy)]
struct ClockView<'a> {
    chains: &'a [BoardChainId],
    positions: &'a [u32],
}

impl ClockView<'_> {
    fn reached(self, chain: BoardChainId) -> Option<u32> {
        let idx = self.chains.binary_search(&chain).ok()?;
        self.positions.get(idx).copied()
    }

    fn entries(self) -> impl Iterator<Item = (BoardChainId, u32)> {
        self.chains
            .iter()
            .copied()
            .zip(self.positions.iter().copied())
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BoardAncestry {
    pub(crate) events: IndexMap<EventId, PlacedEvent>,
    pub(crate) sets: IndexSet<Box<[BoardChainId]>>,
    pub(crate) positions: Vec<u32>,
    pub(crate) chain_lengths: Vec<u32>,
    pub(crate) last_chain: BTreeMap<ReplicaId, BoardChainId>,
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

        let mut in_deg = vec![0usize; count];
        let mut out: Vec<Vec<usize>> = vec![Vec::new(); count];
        for i in 0..count {
            let anc = indexed[i].1;
            for j in (i + 1)..count {
                let desc = indexed[j].1;
                if self.reaches(desc, anc) {
                    out[i].push(j);
                    in_deg[j] += 1;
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
        let mut dep_sets = Vec::with_capacity(deps.len());
        for &dep_id in &deps {
            let Some(dep) = self.events.get(&dep_id) else {
                continue;
            };
            dep_digests.push(dep.ancestry_digest);
            dep_sets.push(dep.clock_set);
            let dep_view = self.clock_view(dep);
            merge_clock(&mut scratch.clock, dep_view, &mut scratch.spare);
            raise_clock(&mut scratch.clock, dep.chain, dep.pos);
        }

        let stand_in_flag = if kind == PlacedKind::StandIn {
            StandInFlag::StandIn
        } else {
            StandInFlag::Normal
        };
        let ancestry_digest = compute_ancestry_digest(&content_digest, &dep_digests, stand_in_flag);

        let (clock_set, clock_start) = self.store_clock(&scratch.clock, &dep_sets);
        let (chain, pos) = self.assign_chain(&scratch.clock, replica, kind);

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

    pub(crate) fn finalize_frontier(&mut self) {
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
        self.placed_frontier = frontier;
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

    fn clock_view(&self, node: &PlacedEvent) -> ClockView<'_> {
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
        dep_sets: &[BoardSetId],
    ) -> (BoardSetId, usize) {
        if clock.is_empty() {
            let (idx, _) = self.sets.insert_full(Box::new([]));
            return (BoardSetId::from_index(idx), 0);
        }
        let chains_iter = clock.iter().map(|(c, _)| *c);
        let reused_set = dep_sets.iter().copied().find(|set_id| {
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
        kind: PlacedKind,
    ) -> (BoardChainId, u32) {
        if kind != PlacedKind::StandIn
            && let Some(rep) = replica
            && let Some(&chain) = self.last_chain.get(&rep)
            && self.extends(clock, chain)
            && let Some(length) = self.chain_lengths.get_mut(chain.index())
        {
            let pos = *length;
            *length = length.saturating_add(1);
            return (chain, pos);
        }
        let chain = BoardChainId::from_index(self.chain_lengths.len());
        self.chain_lengths.push(1);
        if let Some(rep) = replica {
            self.last_chain.insert(rep, chain);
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
}

#[derive(Default)]
pub(crate) struct ClockScratch {
    clock: Vec<(BoardChainId, u32)>,
    spare: Vec<(BoardChainId, u32)>,
}

fn reached_in_clock(clock: &[(BoardChainId, u32)], chain: BoardChainId) -> Option<u32> {
    clock
        .binary_search_by_key(&chain, |(c, _)| *c)
        .ok()
        .and_then(|idx| clock.get(idx))
        .map(|(_, pos)| *pos)
}

fn merge_clock(
    clock: &mut Vec<(BoardChainId, u32)>,
    other: ClockView<'_>,
    spare: &mut Vec<(BoardChainId, u32)>,
) {
    spare.clear();
    let (mut mine, mut theirs) = (clock.iter().copied().peekable(), other.entries().peekable());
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

fn raise_clock(clock: &mut Vec<(BoardChainId, u32)>, chain: BoardChainId, pos: u32) {
    match clock.binary_search_by_key(&chain, |(c, _)| *c) {
        Ok(idx) => {
            if let Some(slot) = clock.get_mut(idx) {
                slot.1 = slot.1.max(pos);
            }
        }
        Err(idx) => clock.insert(idx, (chain, pos)),
    }
}
