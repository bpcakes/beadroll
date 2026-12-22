use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap};

use super::{BoardAncestry, BoardChainId, BoardSetId};
use crate::id::EventId;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Waiter {
    Barrier(usize),
    Node(usize),
}

#[derive(Clone, Copy)]
enum NodeStage {
    OwnChain,
    Base,
    Patch(usize),
    Ready,
}

struct BaseBarrier {
    reqs: Vec<(BoardChainId, usize)>,
    cursor: usize,
    ready: bool,
    waiters: Vec<usize>,
}

struct NodeWatch {
    id: EventId,
    chain: BoardChainId,
    chain_idx: usize,
    base: Option<usize>,
    patch_reqs: Vec<(BoardChainId, usize)>,
    stage: NodeStage,
}

type ChainWaiters = BTreeMap<BoardChainId, BinaryHeap<Reverse<(usize, Waiter)>>>;

struct WatchState {
    barriers: Vec<BaseBarrier>,
    nodes: Vec<NodeWatch>,
    next_idx: BTreeMap<BoardChainId, usize>,
    waiters: ChainWaiters,
    ready: BinaryHeap<Reverse<(EventId, usize)>>,
}

impl WatchState {
    fn park_if_needed(&mut self, (chain, required): (BoardChainId, usize), waiter: Waiter) -> bool {
        let emitted = self.next_idx.get(&chain).copied().unwrap_or(0);
        if emitted >= required {
            return false;
        }
        self.waiters
            .entry(chain)
            .or_default()
            .push(Reverse((required, waiter)));
        true
    }
}

/// Edge-free watch-chain Kahn ordering over the induced poset `(V_T, ancestry.reaches)`.
/// Evaluates shared base clocks once per distinct `(clock_set, clock_start)` via shared
/// barriers and parks each node/barrier on one unsatisfied chain at a time, using
/// `O(|V_T| + sum distinct base sizes)` memory even on complete bipartite posets.
pub(super) fn poset_order(ancestry: &BoardAncestry, nodes: &[EventId]) -> Vec<EventId> {
    let mut indexed: Vec<(usize, EventId)> = nodes
        .iter()
        .filter_map(|&id| ancestry.events.get_index_of(&id).map(|topo| (topo, id)))
        .collect();
    indexed.sort_unstable_by_key(|&(topo, id)| (topo, id));
    indexed.dedup_by_key(|(_, id)| *id);
    if indexed.len() <= 1 {
        return indexed.into_iter().map(|(_, id)| id).collect();
    }

    let mut state = build_watch_state(ancestry, &indexed);
    for bid in 0..state.barriers.len() {
        advance_barrier(bid, &mut state, &mut Vec::new());
    }
    for v_idx in 0..state.nodes.len() {
        advance_node(v_idx, &mut state);
    }

    let mut ordered = Vec::with_capacity(indexed.len());
    let mut woken_barriers = Vec::new();
    let mut woken_nodes = Vec::new();
    while let Some(Reverse((id, u_idx))) = state.ready.pop() {
        ordered.push(id);
        let chain = state.nodes[u_idx].chain;
        let new_next = {
            let slot = state.next_idx.entry(chain).or_insert(0);
            *slot += 1;
            *slot
        };
        woken_barriers.clear();
        woken_nodes.clear();
        if let Some(heap) = state.waiters.get_mut(&chain) {
            while let Some(&Reverse((req_idx, waiter))) = heap.peek() {
                if req_idx > new_next {
                    break;
                }
                heap.pop();
                match waiter {
                    Waiter::Barrier(bid) => woken_barriers.push(bid),
                    Waiter::Node(v_idx) => woken_nodes.push(v_idx),
                }
            }
        }
        for &bid in &woken_barriers {
            advance_barrier(bid, &mut state, &mut woken_nodes);
        }
        for &v_idx in &woken_nodes {
            advance_node(v_idx, &mut state);
        }
    }
    ordered
}

fn build_watch_state(ancestry: &BoardAncestry, indexed: &[(usize, EventId)]) -> WatchState {
    let mut chain_nodes: BTreeMap<BoardChainId, Vec<u32>> = BTreeMap::new();
    let mut node_chain_idx = Vec::with_capacity(indexed.len());
    for &(_, id) in indexed {
        if let Some(node) = ancestry.events.get(&id) {
            let positions = chain_nodes.entry(node.chain).or_default();
            node_chain_idx.push((node.chain, positions.len()));
            positions.push(node.pos);
        }
    }

    let mut base_ids: BTreeMap<(BoardSetId, usize), usize> = BTreeMap::new();
    let mut barriers: Vec<BaseBarrier> = Vec::new();
    let mut watch_nodes = Vec::with_capacity(indexed.len());

    for (idx, &(_, id)) in indexed.iter().enumerate() {
        let Some(node) = ancestry.events.get(&id) else {
            continue;
        };
        let (chain, chain_idx) = node_chain_idx[idx];
        let base_ref = (node.clock_set, node.clock_start);
        let base_view = ancestry.base_view(base_ref.0, base_ref.1);
        let base_id = if base_view.len() == 0 {
            None
        } else {
            let bid = match base_ids.get(&base_ref).copied() {
                Some(existing) => existing,
                None => {
                    let reqs = collect_base_reqs(base_view, &chain_nodes);
                    let ready = reqs.is_empty();
                    let next_bid = barriers.len();
                    barriers.push(BaseBarrier {
                        reqs,
                        cursor: 0,
                        ready,
                        waiters: Vec::new(),
                    });
                    base_ids.insert(base_ref, next_bid);
                    next_bid
                }
            };
            (!barriers[bid].ready).then_some(bid)
        };

        let patch = ancestry
            .clock_view(node)
            .patch_entries()
            .filter(|&(c, _)| c != chain);
        let patch_reqs = collect_reqs(&chain_nodes, patch);

        watch_nodes.push(NodeWatch {
            id,
            chain,
            chain_idx,
            base: base_id,
            patch_reqs,
            stage: NodeStage::OwnChain,
        });
    }

    WatchState {
        barriers,
        nodes: watch_nodes,
        next_idx: BTreeMap::new(),
        waiters: BTreeMap::new(),
        ready: BinaryHeap::new(),
    }
}

fn chain_requirement(
    chain: BoardChainId,
    positions: &[u32],
    seen_pos: u32,
) -> Option<(BoardChainId, usize)> {
    let count = positions.partition_point(|&pos| pos <= seen_pos);
    (count > 0).then_some((chain, count))
}

fn collect_reqs(
    chain_nodes: &BTreeMap<BoardChainId, Vec<u32>>,
    entries: impl Iterator<Item = (BoardChainId, u32)>,
) -> Vec<(BoardChainId, usize)> {
    entries
        .filter_map(|(chain, seen_pos)| {
            chain_requirement(chain, chain_nodes.get(&chain)?, seen_pos)
        })
        .collect()
}

fn collect_base_reqs(
    base: super::BaseView<'_>,
    chain_nodes: &BTreeMap<BoardChainId, Vec<u32>>,
) -> Vec<(BoardChainId, usize)> {
    if base.len() <= chain_nodes.len() {
        return collect_reqs(chain_nodes, base.entries());
    }
    chain_nodes
        .iter()
        .filter_map(|(&chain, positions)| chain_requirement(chain, positions, base.reached(chain)?))
        .collect()
}

fn advance_barrier(bid: usize, state: &mut WatchState, woken_nodes: &mut Vec<usize>) {
    if state.barriers[bid].ready {
        return;
    }
    loop {
        let barrier = &mut state.barriers[bid];
        let Some(&req) = barrier.reqs.get(barrier.cursor) else {
            barrier.ready = true;
            woken_nodes.append(&mut barrier.waiters);
            return;
        };
        barrier.cursor += 1;
        if state.park_if_needed(req, Waiter::Barrier(bid)) {
            return;
        }
    }
}

fn advance_node(v_idx: usize, state: &mut WatchState) {
    loop {
        match state.nodes[v_idx].stage {
            NodeStage::OwnChain => {
                let node = &state.nodes[v_idx];
                if state.park_if_needed((node.chain, node.chain_idx), Waiter::Node(v_idx)) {
                    return;
                }
                state.nodes[v_idx].stage = NodeStage::Base;
            }
            NodeStage::Base => {
                if let Some(bid) = state.nodes[v_idx].base
                    && !state.barriers[bid].ready
                {
                    state.barriers[bid].waiters.push(v_idx);
                    return;
                }
                state.nodes[v_idx].stage = NodeStage::Patch(0);
            }
            NodeStage::Patch(k) => {
                let Some(&req) = state.nodes[v_idx].patch_reqs.get(k) else {
                    state.nodes[v_idx].stage = NodeStage::Ready;
                    state.ready.push(Reverse((state.nodes[v_idx].id, v_idx)));
                    return;
                };
                state.nodes[v_idx].stage = NodeStage::Patch(k + 1);
                if state.park_if_needed(req, Waiter::Node(v_idx)) {
                    return;
                }
            }
            NodeStage::Ready => return,
        }
    }
}
