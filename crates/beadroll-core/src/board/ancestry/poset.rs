use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap};

use super::clock::ClockView;
use super::{BoardAncestry, BoardChainId, PlacedEvent};
use crate::id::EventId;

pub(super) fn poset_order(ancestry: &BoardAncestry, nodes: &[EventId]) -> Vec<EventId> {
    let mut indexed: Vec<(usize, EventId)> = nodes
        .iter()
        .filter_map(|&id| ancestry.events.get_index_of(&id).map(|topo| (topo, id)))
        .collect();
    indexed.sort_unstable_by_key(|&(topo, id)| (topo, id));
    indexed.dedup_by_key(|(_, id)| *id);
    let count = indexed.len();
    if count <= 1 {
        return indexed.into_iter().map(|(_, id)| id).collect();
    }

    // Sparse chain-cover reduction with same-chain incremental pruning: each node links to its
    // immediate predecessor on its own chain, and emits cross-chain edges only where its clock
    // advances past that predecessor (skipping unchanged shared bases in O(1) / O(|patch|)).
    let mut by_chain: BTreeMap<BoardChainId, Vec<(u32, usize)>> = BTreeMap::new();
    for (idx, &(_, id)) in indexed.iter().enumerate() {
        if let Some(node) = ancestry.events.get(&id) {
            by_chain
                .entry(node.chain)
                .or_default()
                .push((node.pos, idx));
        }
    }

    let mut in_deg = vec![0usize; count];
    let mut out: Vec<Vec<usize>> = vec![Vec::new(); count];
    let mut prev_on_chain: BTreeMap<BoardChainId, usize> = BTreeMap::new();

    for (v_idx, &(_, v_id)) in indexed.iter().enumerate() {
        let Some(v_node) = ancestry.events.get(&v_id) else {
            continue;
        };
        let prev_idx = prev_on_chain.insert(v_node.chain, v_idx);
        if let Some(p_idx) = prev_idx {
            out[p_idx].push(v_idx);
            in_deg[v_idx] += 1;
        }
        let prev_node = prev_idx.and_then(|p| ancestry.events.get(&indexed[p].1));
        add_cross_chain_edges(
            ancestry,
            v_idx,
            v_node,
            prev_node,
            &by_chain,
            &mut out,
            &mut in_deg,
        );
    }

    run_min_id_kahn(&indexed, &out, &mut in_deg)
}

fn add_cross_chain_edges(
    ancestry: &BoardAncestry,
    v_idx: usize,
    v_node: &PlacedEvent,
    prev_node: Option<&PlacedEvent>,
    by_chain: &BTreeMap<BoardChainId, Vec<(u32, usize)>>,
    out: &mut [Vec<usize>],
    in_deg: &mut [usize],
) {
    if prev_node.is_some_and(|p| {
        p.clock_set == v_node.clock_set
            && p.clock_start == v_node.clock_start
            && p.patch_start == v_node.patch_start
            && p.patch_len == v_node.patch_len
    }) {
        return;
    }

    let v_view = ancestry.clock_view(v_node);
    let prev_view = prev_node.map(|p| ancestry.clock_view(p));

    if prev_node
        .is_some_and(|p| p.clock_set == v_node.clock_set && p.clock_start == v_node.clock_start)
    {
        for (chain, seen_pos) in v_view.patch_entries() {
            if chain != v_node.chain
                && let Some(list) = by_chain.get(&chain)
            {
                connect_if_advanced(list, seen_pos, prev_view, chain, v_idx, out, in_deg);
            }
        }
        return;
    }

    if v_view.len_upper_bound() <= by_chain.len() {
        for (chain, seen_pos) in v_view.entries() {
            if let Some(list) = by_chain.get(&chain) {
                connect_if_advanced(list, seen_pos, prev_view, chain, v_idx, out, in_deg);
            }
        }
    } else {
        for (&chain, list) in by_chain {
            if chain != v_node.chain
                && let Some(seen_pos) = v_view.reached(chain)
            {
                connect_if_advanced(list, seen_pos, prev_view, chain, v_idx, out, in_deg);
            }
        }
    }
}

fn run_min_id_kahn(
    indexed: &[(usize, EventId)],
    out: &[Vec<usize>],
    in_deg: &mut [usize],
) -> Vec<EventId> {
    let mut ready: BinaryHeap<Reverse<(EventId, usize)>> = BinaryHeap::new();
    for (idx, &deg) in in_deg.iter().enumerate() {
        if deg == 0 {
            ready.push(Reverse((indexed[idx].1, idx)));
        }
    }
    let mut ordered = Vec::with_capacity(indexed.len());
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

fn connect_if_advanced(
    list: &[(u32, usize)],
    seen_pos: u32,
    prev_view: Option<ClockView<'_>>,
    chain: BoardChainId,
    v_idx: usize,
    out: &mut [Vec<usize>],
    in_deg: &mut [usize],
) {
    let k = list.partition_point(|&(p, _)| p <= seen_pos);
    let Some(&(u_pos, u_idx)) = k.checked_sub(1).and_then(|idx| list.get(idx)) else {
        return;
    };
    if u_idx >= v_idx {
        return;
    }
    if prev_view.is_some_and(|pv| pv.reached(chain).is_some_and(|pp| pp >= u_pos)) {
        return;
    }
    out[u_idx].push(v_idx);
    in_deg[v_idx] += 1;
}
