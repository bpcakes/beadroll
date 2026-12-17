use std::collections::BTreeMap;

use super::{BoardChainId, PlacedEvent};
use crate::id::ReplicaId;

pub(crate) const MAX_PATCH_LEN: usize = 16;
pub(super) const PATCH_MIN_BASE_LEN: usize = 16;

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

    pub(crate) fn len_upper_bound(self) -> usize {
        self.base.len() + self.patch_chains.len()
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

#[derive(Clone, Debug, Default)]
pub(crate) struct StrictPastClock {
    max_pos: BTreeMap<BoardChainId, u32>,
}

impl StrictPastClock {
    pub(crate) fn raise(&mut self, chain: BoardChainId, pos: u32) {
        self.max_pos
            .entry(chain)
            .and_modify(|slot| *slot = (*slot).max(pos))
            .or_insert(pos);
    }

    pub(crate) fn reaches_chain_pos(&self, chain: BoardChainId, pos: u32) -> bool {
        self.max_pos.get(&chain).is_some_and(|&seen| seen >= pos)
    }

    pub(crate) fn reaches_node(&self, node: &PlacedEvent) -> bool {
        self.reaches_chain_pos(node.chain, node.pos)
    }

    pub(crate) fn union_with(&self, other: &Self) -> Self {
        let mut merged = self.clone();
        for (&chain, &pos) in &other.max_pos {
            merged.raise(chain, pos);
        }
        merged
    }
}

#[derive(Default)]
pub(super) struct ChainBook {
    pub(super) last_chain: BTreeMap<ReplicaId, BoardChainId>,
    pub(super) chain_owners: Vec<Option<ReplicaId>>,
}

#[derive(Default)]
pub(crate) struct ClockScratch {
    pub(crate) clock: Vec<(BoardChainId, u32)>,
    pub(crate) patch: Vec<(BoardChainId, u32)>,
    pub(crate) spare: Vec<(BoardChainId, u32)>,
    pub(super) chains: ChainBook,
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
