use std::collections::{BTreeMap, BTreeSet, VecDeque};

use super::super::ancestry::{BoardAncestry, BoardChainId};
use super::super::event::BoardOp;
use super::super::state::BoardProjection;
use super::chain::{DepCapacity, SettledCandidate};
use super::dag::{ConnectorDag, DagNodeKind};
use super::history::BoardHistoricalGraph;
use crate::id::EventId;

const TARGET_WORDS: usize = 4;
const MAX_BITSET_TARGETS: usize = TARGET_WORDS * 64;

type TargetBits = [u64; TARGET_WORDS];

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum NodeViability {
    Viable,
    Unviable,
}

fn set_bit(bits: &mut TargetBits, idx: usize) {
    bits[idx / 64] |= 1u64 << (idx % 64);
}

fn has_bit(bits: &TargetBits, idx: usize) -> bool {
    (bits[idx / 64] & (1u64 << (idx % 64))) != 0
}

fn or_bits(dst: &mut TargetBits, src: &TargetBits) {
    for (d, &s) in dst.iter_mut().zip(src.iter()) {
        *d |= s;
    }
}

fn op_target_ids(op: &BoardOp) -> [Option<EventId>; 2] {
    match op {
        BoardOp::ThreadOpen { .. } | BoardOp::Checkpoint => [None, None],
        BoardOp::MessageAdd {
            thread_uid,
            reply_to,
            ..
        } => [Some(*thread_uid), *reply_to],
        BoardOp::ThreadStatus { thread_uid, .. } | BoardOp::ThreadAwait { thread_uid, .. } => {
            [Some(*thread_uid), None]
        }
        BoardOp::MessageRetract { message_uid, .. } => [Some(*message_uid), None],
    }
}

#[derive(Clone, Copy)]
enum TrackedTarget {
    Candidate(EventId),
    Surviving {
        id: EventId,
        chain: BoardChainId,
        pos: u32,
    },
}

fn collect_all_targets(
    candidates: &[SettledCandidate],
    dag: &ConnectorDag,
    surviving: &BoardProjection,
    history: &mut BoardHistoricalGraph,
) -> Vec<TrackedTarget> {
    let mut seen: BTreeSet<EventId> = BTreeSet::new();
    let mut targets = Vec::new();
    let ancestry = surviving.ancestry();

    for &node in &dag.topo {
        let DagNodeKind::Candidate(u) = dag.node_kinds[node] else {
            continue;
        };
        for target in op_target_ids(&candidates[u].op).into_iter().flatten() {
            if !seen.insert(target) {
                continue;
            }
            if dag.cand_node_of.contains_key(&target) {
                targets.push(TrackedTarget::Candidate(target));
            } else if let Some(placed) = ancestry.get(target)
                && history.is_verified_surviving(target, surviving)
            {
                targets.push(TrackedTarget::Surviving {
                    id: target,
                    chain: placed.chain,
                    pos: placed.pos,
                });
            }
        }
    }
    targets
}

struct NonVerifiedGraph {
    node_index: BTreeMap<EventId, usize>,
    node_ids: Vec<EventId>,
    children: Vec<Vec<usize>>,
    direct_verified: Vec<Vec<EventId>>,
    topo: Vec<usize>,
}

fn collect_non_verified_graph(
    candidates: &[SettledCandidate],
    surviving: &BoardProjection,
    history: &mut BoardHistoricalGraph,
    cyclic: &BTreeSet<EventId>,
) -> NonVerifiedGraph {
    history.ensure_settled();
    let mut node_index: BTreeMap<EventId, usize> = BTreeMap::new();
    let mut node_ids: Vec<EventId> = Vec::new();
    let mut queue: VecDeque<EventId> = VecDeque::new();
    for cand in candidates {
        if !cyclic.contains(&cand.id) && !node_index.contains_key(&cand.id) {
            let idx = node_ids.len();
            node_index.insert(cand.id, idx);
            node_ids.push(cand.id);
            queue.push_back(cand.id);
        }
    }
    let init_len = node_ids.len();
    let mut children = vec![Vec::new(); init_len];
    let mut direct_verified = vec![Vec::new(); init_len];
    let mut indegree = vec![0usize; init_len];

    while let Some(id) = queue.pop_front() {
        let Some(&u) = node_index.get(&id) else {
            continue;
        };
        let deps: Vec<EventId> = history.traversable_deps(id, surviving).into_owned();
        for dep in deps {
            if cyclic.contains(&dep) {
                continue;
            }
            if history.is_verified_surviving(dep, surviving) {
                direct_verified[u].push(dep);
                continue;
            }
            let p = if let Some(&existing) = node_index.get(&dep) {
                existing
            } else {
                let idx = node_ids.len();
                node_index.insert(dep, idx);
                node_ids.push(dep);
                children.push(Vec::new());
                direct_verified.push(Vec::new());
                indegree.push(0);
                queue.push_back(dep);
                idx
            };
            if p != u {
                children[p].push(u);
                indegree[u] += 1;
            }
        }
    }

    let n = node_ids.len();
    let mut ready: Vec<usize> = (0..n).filter(|&u| indegree[u] == 0).collect();
    let mut topo = Vec::with_capacity(n);
    while let Some(u) = ready.pop() {
        topo.push(u);
        for &child in &children[u] {
            indegree[child] = indegree[child].saturating_sub(1);
            if indegree[child] == 0 {
                ready.push(child);
            }
        }
    }
    NonVerifiedGraph {
        node_index,
        node_ids,
        children,
        direct_verified,
        topo,
    }
}

fn surviving_node_mask(
    sv: EventId,
    ancestry: &BoardAncestry,
    surv_by_chain: &BTreeMap<BoardChainId, Vec<(u32, usize)>>,
) -> TargetBits {
    let mut bits = [0u64; TARGET_WORDS];
    if surv_by_chain.is_empty() {
        return bits;
    }
    let Some(sv_node) = ancestry.get(sv) else {
        return bits;
    };
    if let Some(entries) = surv_by_chain.get(&sv_node.chain) {
        for &(pos, bit) in entries {
            if pos > sv_node.pos {
                break;
            }
            set_bit(&mut bits, bit);
        }
    }
    let view = ancestry.clock_view(sv_node);
    let view_len = view.base.len() + view.patch_chains.len();
    if view_len <= surv_by_chain.len() {
        for (chain, seen) in view.entries() {
            if let Some(entries) = surv_by_chain.get(&chain) {
                for &(pos, bit) in entries {
                    if pos > seen {
                        break;
                    }
                    set_bit(&mut bits, bit);
                }
            }
        }
    } else {
        for (&chain, entries) in surv_by_chain {
            if let Some(seen) = view.reached(chain) {
                for &(pos, bit) in entries {
                    if pos > seen {
                        break;
                    }
                    set_bit(&mut bits, bit);
                }
            }
        }
    }
    bits
}

struct ExactReachability {
    target_reached: Vec<[bool; 2]>,
    has_verified_ancestor: Vec<bool>,
}

/// Compute exact reachability for ALL referenced targets across bounded 256-bit batches reusing a
/// single `O(N)` bitset buffer (32 bytes per node), plus per-candidate verified-ancestor flags.
fn compute_exact_reachability(
    candidates: &[SettledCandidate],
    dag: &ConnectorDag,
    surviving: &BoardProjection,
    history: &mut BoardHistoricalGraph,
    cyclic: &BTreeSet<EventId>,
) -> ExactReachability {
    let targets = collect_all_targets(candidates, dag, surviving, history);
    let needs_zero_dep_check = candidates
        .iter()
        .any(|c| c.dep_capacity == DepCapacity::ZeroDepsOnly);
    let mut target_reached = vec![[false; 2]; candidates.len()];
    let mut has_verified_ancestor = vec![false; candidates.len()];
    if targets.is_empty() && !needs_zero_dep_check {
        return ExactReachability {
            target_reached,
            has_verified_ancestor,
        };
    }

    let graph = collect_non_verified_graph(candidates, surviving, history, cyclic);
    let n = graph.node_ids.len();

    if needs_zero_dep_check {
        let mut node_has_sv: Vec<bool> = graph
            .direct_verified
            .iter()
            .map(|list| !list.is_empty())
            .collect();
        for &u in &graph.topo {
            if node_has_sv[u] {
                for &child in &graph.children[u] {
                    node_has_sv[child] = true;
                }
            }
        }
        for (idx, cand) in candidates.iter().enumerate() {
            if let Some(&u) = graph.node_index.get(&cand.id) {
                has_verified_ancestor[idx] = node_has_sv[u];
            }
        }
    }

    if targets.is_empty() {
        return ExactReachability {
            target_reached,
            has_verified_ancestor,
        };
    }

    let cand_ops: Vec<[Option<EventId>; 2]> =
        candidates.iter().map(|c| op_target_ids(&c.op)).collect();
    let cand_nv_idx: Vec<Option<usize>> = candidates
        .iter()
        .map(|c| graph.node_index.get(&c.id).copied())
        .collect();
    let mut node_bits: Vec<TargetBits> = vec![[0u64; TARGET_WORDS]; n];
    let ancestry = surviving.ancestry();

    for chunk in targets.chunks(MAX_BITSET_TARGETS) {
        run_bitset_batch(
            chunk,
            &graph,
            ancestry,
            &cand_ops,
            &cand_nv_idx,
            &mut node_bits,
            &mut target_reached,
        );
    }

    ExactReachability {
        target_reached,
        has_verified_ancestor,
    }
}

fn run_bitset_batch(
    chunk: &[TrackedTarget],
    graph: &NonVerifiedGraph,
    ancestry: &BoardAncestry,
    cand_ops: &[[Option<EventId>; 2]],
    cand_nv_idx: &[Option<usize>],
    node_bits: &mut [TargetBits],
    target_reached: &mut [[bool; 2]],
) {
    node_bits.fill([0u64; TARGET_WORDS]);
    let mut bit_of: BTreeMap<EventId, usize> = BTreeMap::new();
    let mut cand_bits: BTreeMap<EventId, usize> = BTreeMap::new();
    let mut surv_by_chain: BTreeMap<BoardChainId, Vec<(u32, usize)>> = BTreeMap::new();

    for (bit, &target) in chunk.iter().enumerate() {
        match target {
            TrackedTarget::Candidate(id) => {
                bit_of.insert(id, bit);
                cand_bits.insert(id, bit);
            }
            TrackedTarget::Surviving { id, chain, pos } => {
                bit_of.insert(id, bit);
                surv_by_chain.entry(chain).or_default().push((pos, bit));
            }
        }
    }
    for entries in surv_by_chain.values_mut() {
        entries.sort_unstable();
    }

    if !surv_by_chain.is_empty() {
        let mut sv_cache: BTreeMap<EventId, TargetBits> = BTreeMap::new();
        for (u, direct) in graph.direct_verified.iter().enumerate() {
            for &sv in direct {
                let mask = *sv_cache
                    .entry(sv)
                    .or_insert_with(|| surviving_node_mask(sv, ancestry, &surv_by_chain));
                or_bits(&mut node_bits[u], &mask);
            }
        }
    }

    for &u in &graph.topo {
        let mut prop = node_bits[u];
        if let Some(&bit) = cand_bits.get(&graph.node_ids[u]) {
            set_bit(&mut prop, bit);
        }
        for &child in &graph.children[u] {
            or_bits(&mut node_bits[child], &prop);
        }
    }

    for (idx, targets) in cand_ops.iter().enumerate() {
        let Some(u) = cand_nv_idx[idx] else {
            continue;
        };
        for (slot, target_opt) in targets.iter().enumerate() {
            if let Some(target_id) = target_opt
                && let Some(&bit) = bit_of.get(target_id)
                && has_bit(&node_bits[u], bit)
            {
                target_reached[idx][slot] = true;
            }
        }
    }
}

pub(super) fn compute_candidate_viability(
    candidates: &[SettledCandidate],
    dag: &ConnectorDag,
    surviving: &BoardProjection,
    history: &mut BoardHistoricalGraph,
    cyclic: &BTreeSet<EventId>,
) -> Vec<NodeViability> {
    let reach = compute_exact_reachability(candidates, dag, surviving, history, cyclic);
    let mut viable = vec![NodeViability::Unviable; candidates.len()];
    let mut viable_threads: BTreeSet<EventId> = BTreeSet::new();
    let mut viable_messages: BTreeMap<EventId, EventId> = BTreeMap::new();

    for &node in &dag.topo {
        let DagNodeKind::Candidate(u) = dag.node_kinds[node] else {
            continue;
        };
        let cand = &candidates[u];
        if cand.dep_capacity == DepCapacity::ZeroDepsOnly && reach.has_verified_ancestor[u] {
            continue;
        }
        let ok = match &cand.op {
            BoardOp::ThreadOpen { .. } => true,
            BoardOp::MessageAdd {
                thread_uid,
                reply_to,
                ..
            } => {
                let thread_ok = reach.target_reached[u][0]
                    && thread_exists(*thread_uid, &viable_threads, surviving, history);
                let reply_ok = reply_to.is_none_or(|rt| {
                    reach.target_reached[u][1]
                        && reply_exists(rt, *thread_uid, &viable_messages, surviving, history)
                });
                thread_ok && reply_ok
            }
            BoardOp::ThreadStatus { thread_uid, .. } | BoardOp::ThreadAwait { thread_uid, .. } => {
                reach.target_reached[u][0]
                    && thread_exists(*thread_uid, &viable_threads, surviving, history)
            }
            BoardOp::MessageRetract { message_uid, .. } => {
                reach.target_reached[u][0]
                    && message_exists(*message_uid, &viable_messages, surviving, history)
            }
            BoardOp::Checkpoint => false,
        };
        if ok {
            viable[u] = NodeViability::Viable;
            match &cand.op {
                BoardOp::ThreadOpen { .. } => {
                    viable_threads.insert(cand.id);
                    viable_messages.insert(cand.id, cand.id);
                }
                BoardOp::MessageAdd { thread_uid, .. } => {
                    viable_messages.insert(cand.id, *thread_uid);
                }
                _ => {}
            }
        }
    }
    viable
}

fn thread_exists(
    thread_uid: EventId,
    viable_threads: &BTreeSet<EventId>,
    surviving: &BoardProjection,
    history: &mut BoardHistoricalGraph,
) -> bool {
    viable_threads.contains(&thread_uid)
        || (surviving.thread(thread_uid).is_some()
            && history.is_verified_surviving(thread_uid, surviving))
}

fn message_exists(
    msg_uid: EventId,
    viable_messages: &BTreeMap<EventId, EventId>,
    surviving: &BoardProjection,
    history: &mut BoardHistoricalGraph,
) -> bool {
    viable_messages.contains_key(&msg_uid)
        || (surviving.message(msg_uid).is_some()
            && history.is_verified_surviving(msg_uid, surviving))
}

fn reply_exists(
    reply_uid: EventId,
    thread_uid: EventId,
    viable_messages: &BTreeMap<EventId, EventId>,
    surviving: &BoardProjection,
    history: &mut BoardHistoricalGraph,
) -> bool {
    viable_messages.get(&reply_uid) == Some(&thread_uid)
        || (surviving
            .message(reply_uid)
            .is_some_and(|m| m.thread_uid == thread_uid)
            && history.is_verified_surviving(reply_uid, surviving))
}
