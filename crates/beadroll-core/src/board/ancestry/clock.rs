use std::collections::BTreeMap;

use super::BoardChainId;
use crate::id::ReplicaId;

#[derive(Clone, Copy)]
pub(crate) struct ClockView<'a> {
    pub(crate) chains: &'a [BoardChainId],
    pub(crate) positions: &'a [u32],
}

impl ClockView<'_> {
    pub(crate) fn reached(self, chain: BoardChainId) -> Option<u32> {
        let idx = self.chains.binary_search(&chain).ok()?;
        self.positions.get(idx).copied()
    }

    pub(crate) fn entries(self) -> impl Iterator<Item = (BoardChainId, u32)> {
        self.chains
            .iter()
            .copied()
            .zip(self.positions.iter().copied())
    }
}

#[derive(Default)]
pub(crate) struct ClockScratch {
    pub(crate) clock: Vec<(BoardChainId, u32)>,
    pub(super) spare: Vec<(BoardChainId, u32)>,
    pub(super) last_chain: BTreeMap<ReplicaId, BoardChainId>,
    pub(super) chain_owners: Vec<Option<ReplicaId>>,
}

pub(crate) fn reached_in_clock(clock: &[(BoardChainId, u32)], chain: BoardChainId) -> Option<u32> {
    clock
        .binary_search_by_key(&chain, |(c, _)| *c)
        .ok()
        .and_then(|idx| clock.get(idx))
        .map(|(_, pos)| *pos)
}

pub(super) fn merge_clock(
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

pub(super) fn raise_clock(clock: &mut Vec<(BoardChainId, u32)>, chain: BoardChainId, pos: u32) {
    match clock.binary_search_by_key(&chain, |(c, _)| *c) {
        Ok(idx) => {
            if let Some(slot) = clock.get_mut(idx) {
                slot.1 = slot.1.max(pos);
            }
        }
        Err(idx) => clock.insert(idx, (chain, pos)),
    }
}

pub(super) fn connect_latest_reached(
    list: &[(u32, usize)],
    seen_pos: u32,
    v_idx: usize,
    out: &mut [Vec<usize>],
    in_deg: &mut [usize],
) {
    let k = list.partition_point(|&(p, _)| p <= seen_pos);
    if let Some(&(_, u_idx)) = k.checked_sub(1).and_then(|idx| list.get(idx))
        && u_idx < v_idx
    {
        out[u_idx].push(v_idx);
        in_deg[v_idx] += 1;
    }
}
