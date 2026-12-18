use std::collections::{BTreeMap, BTreeSet, VecDeque};

use super::super::ancestry::{BoardAncestry, BoardChainId};
use super::super::event::BoardOp;
use super::super::state::BoardProjection;
use super::chain::SettledCandidate;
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

pub(super) fn candidate_target_nodes(
    op: &BoardOp,
    cand_node_of: &BTreeMap<EventId, usize>,
) -> [Option<usize>; 2] {
    match op {
        BoardOp::ThreadOpen { .. } | BoardOp::Checkpoint => [None, None],
        BoardOp::MessageAdd {
            thread_uid,
            reply_to,
            ..
        } => [
            cand_node_of.get(thread_uid).copied(),
            reply_to.and_then(|rt| cand_node_of.get(&rt).copied()),
        ],
        BoardOp::ThreadStatus { thread_uid, .. } | BoardOp::ThreadAwait { thread_uid, .. } => {
            [cand_node_of.get(thread_uid).copied(), None]
        }
        BoardOp::MessageRetract { message_uid, .. } => {
            [cand_node_of.get(message_uid).copied(), None]
        }
    }
}

pub(super) fn compute_target_refs(
    candidates: &[SettledCandidate],
    dag: &ConnectorDag,
    viable: &[NodeViability],
) -> Vec<usize> {
    let mut refs = vec![0usize; dag.node_ids.len()];
    for (idx, cand) in candidates.iter().enumerate() {
        if viable[idx] != NodeViability::Viable {
            continue;
        }
        for target_node in candidate_target_nodes(&cand.op, &dag.cand_node_of)
            .into_iter()
            .flatten()
        {
            refs[target_node] += 1;
        }
    }
    refs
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

struct TargetIndex {
    bit_of: BTreeMap<EventId, usize>,
    cand_bits: BTreeMap<EventId, usize>,
    surv_by_chain: BTreeMap<BoardChainId, Vec<(u32, usize)>>,
}

fn collect_target_index(
    candidates: &[SettledCandidate],
    dag: &ConnectorDag,
    surviving: &BoardProjection,
    history: &mut BoardHistoricalGraph,
) -> TargetIndex {
    let mut bit_of: BTreeMap<EventId, usize> = BTreeMap::new();
    let mut cand_bits: BTreeMap<EventId, usize> = BTreeMap::new();
    let mut surv_by_chain: BTreeMap<BoardChainId, Vec<(u32, usize)>> = BTreeMap::new();
    let ancestry = surviving.ancestry();

    for &node in &dag.topo {
        let DagNodeKind::Candidate(u) = dag.node_kinds[node] else {
            continue;
        };
        for target in op_target_ids(&candidates[u].op).into_iter().flatten() {
            if bit_of.len() >= MAX_BITSET_TARGETS || bit_of.contains_key(&target) {
                continue;
            }
            if dag.cand_node_of.contains_key(&target) {
                let bit = bit_of.len();
                bit_of.insert(target, bit);
                cand_bits.insert(target, bit);
            } else if let Some(placed) = ancestry.get(target)
                && history.is_verified_surviving(target, surviving)
            {
                let bit = bit_of.len();
                bit_of.insert(target, bit);
                surv_by_chain
                    .entry(placed.chain)
                    .or_default()
                    .push((placed.pos, bit));
            }
        }
    }
    for entries in surv_by_chain.values_mut() {
        entries.sort_unstable();
    }
    TargetIndex {
        bit_of,
        cand_bits,
        surv_by_chain,
    }
}

struct ReachabilityTable {
    bit_of: BTreeMap<EventId, usize>,
    cand_bits: BTreeMap<EventId, TargetBits>,
}

impl ReachabilityTable {
    fn reaches(&self, cand_id: EventId, target: EventId) -> Option<bool> {
        let &bit = self.bit_of.get(&target)?;
        Some(
            self.cand_bits
                .get(&cand_id)
                .is_some_and(|bits| has_bit(bits, bit)),
        )
    }
}

struct NonVerifiedGraph {
    node_index: BTreeMap<EventId, usize>,
    node_ids: Vec<EventId>,
    children: Vec<Vec<usize>>,
    direct_verified: Vec<Vec<EventId>>,
    indegree: Vec<usize>,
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
    NonVerifiedGraph {
        node_index,
        node_ids,
        children,
        direct_verified,
        indegree,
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

/// Compute exact reachability for up to 256 distinct targets (surviving and candidate) in a
/// single O(V + E) topological bitset pass with O(N) memory (32 bytes per node).
fn build_reachability_table(
    candidates: &[SettledCandidate],
    dag: &ConnectorDag,
    surviving: &BoardProjection,
    history: &mut BoardHistoricalGraph,
    cyclic: &BTreeSet<EventId>,
) -> ReachabilityTable {
    let targets = collect_target_index(candidates, dag, surviving, history);
    if targets.bit_of.is_empty() {
        return ReachabilityTable {
            bit_of: targets.bit_of,
            cand_bits: BTreeMap::new(),
        };
    }
    let mut graph = collect_non_verified_graph(candidates, surviving, history, cyclic);
    let n = graph.node_ids.len();
    let mut node_bits: Vec<TargetBits> = vec![[0u64; TARGET_WORDS]; n];
    let mut sv_cache: BTreeMap<EventId, TargetBits> = BTreeMap::new();
    let ancestry = surviving.ancestry();

    if !targets.surv_by_chain.is_empty() {
        for (u, direct) in graph.direct_verified.iter().enumerate() {
            for &sv in direct {
                let mask = *sv_cache
                    .entry(sv)
                    .or_insert_with(|| surviving_node_mask(sv, ancestry, &targets.surv_by_chain));
                or_bits(&mut node_bits[u], &mask);
            }
        }
    }

    let mut ready: Vec<usize> = (0..n).filter(|&u| graph.indegree[u] == 0).collect();
    while let Some(u) = ready.pop() {
        let mut prop = node_bits[u];
        if let Some(&bit) = targets.cand_bits.get(&graph.node_ids[u]) {
            set_bit(&mut prop, bit);
        }
        for &child in &graph.children[u] {
            or_bits(&mut node_bits[child], &prop);
            graph.indegree[child] = graph.indegree[child].saturating_sub(1);
            if graph.indegree[child] == 0 {
                ready.push(child);
            }
        }
    }

    let mut cand_bits = BTreeMap::new();
    for cand in candidates {
        if let Some(&idx) = graph.node_index.get(&cand.id) {
            cand_bits.insert(cand.id, node_bits[idx]);
        }
    }
    ReachabilityTable {
        bit_of: targets.bit_of,
        cand_bits,
    }
}

pub(super) fn compute_candidate_viability(
    candidates: &[SettledCandidate],
    dag: &ConnectorDag,
    surviving: &BoardProjection,
    history: &mut BoardHistoricalGraph,
    cyclic: &BTreeSet<EventId>,
) -> Vec<NodeViability> {
    let reach = build_reachability_table(candidates, dag, surviving, history, cyclic);
    let mut viable = vec![NodeViability::Unviable; candidates.len()];
    let mut viable_threads: BTreeSet<EventId> = BTreeSet::new();
    let mut viable_messages: BTreeMap<EventId, EventId> = BTreeMap::new();

    for &node in &dag.topo {
        let DagNodeKind::Candidate(u) = dag.node_kinds[node] else {
            continue;
        };
        let cand = &candidates[u];
        let ok = match &cand.op {
            BoardOp::ThreadOpen { .. } => true,
            BoardOp::MessageAdd {
                thread_uid,
                reply_to,
                ..
            } => {
                let thread_ok = target_thread_viable(
                    cand.id,
                    *thread_uid,
                    &reach,
                    &viable_threads,
                    surviving,
                    history,
                );
                let reply_ok = reply_to.is_none_or(|rt| {
                    target_reply_viable(
                        cand.id,
                        rt,
                        *thread_uid,
                        &reach,
                        &viable_messages,
                        surviving,
                        history,
                    )
                });
                thread_ok && reply_ok
            }
            BoardOp::ThreadStatus { thread_uid, .. } | BoardOp::ThreadAwait { thread_uid, .. } => {
                target_thread_viable(
                    cand.id,
                    *thread_uid,
                    &reach,
                    &viable_threads,
                    surviving,
                    history,
                )
            }
            BoardOp::MessageRetract { message_uid, .. } => target_message_viable(
                cand.id,
                *message_uid,
                &reach,
                &viable_messages,
                surviving,
                history,
            ),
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

fn target_reached_for_viability(
    cand_id: EventId,
    target: EventId,
    reach: &ReachabilityTable,
) -> bool {
    // Targets in the 256-bit bitset have exact O(1) reachability; overflow targets beyond 256
    // are optimistically admitted for DAG scoring and still verified exactly by `dag.rs`/`rekey.rs`.
    reach.reaches(cand_id, target).unwrap_or(true)
}

fn target_thread_viable(
    cand_id: EventId,
    thread_uid: EventId,
    reach: &ReachabilityTable,
    viable_threads: &BTreeSet<EventId>,
    surviving: &BoardProjection,
    history: &mut BoardHistoricalGraph,
) -> bool {
    let exists = viable_threads.contains(&thread_uid)
        || (surviving.thread(thread_uid).is_some()
            && history.is_verified_surviving(thread_uid, surviving));
    exists && target_reached_for_viability(cand_id, thread_uid, reach)
}

fn target_message_viable(
    cand_id: EventId,
    msg_uid: EventId,
    reach: &ReachabilityTable,
    viable_messages: &BTreeMap<EventId, EventId>,
    surviving: &BoardProjection,
    history: &mut BoardHistoricalGraph,
) -> bool {
    let exists = viable_messages.contains_key(&msg_uid)
        || (surviving.message(msg_uid).is_some()
            && history.is_verified_surviving(msg_uid, surviving));
    exists && target_reached_for_viability(cand_id, msg_uid, reach)
}

fn target_reply_viable(
    cand_id: EventId,
    reply_uid: EventId,
    thread_uid: EventId,
    reach: &ReachabilityTable,
    viable_messages: &BTreeMap<EventId, EventId>,
    surviving: &BoardProjection,
    history: &mut BoardHistoricalGraph,
) -> bool {
    let exists = viable_messages.get(&reply_uid) == Some(&thread_uid)
        || (surviving
            .message(reply_uid)
            .is_some_and(|m| m.thread_uid == thread_uid)
            && history.is_verified_surviving(reply_uid, surviving));
    exists && target_reached_for_viability(cand_id, reply_uid, reach)
}
