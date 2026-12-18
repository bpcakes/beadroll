use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap, VecDeque};

use super::super::event::BoardOp;
use super::super::state::BoardProjection;
use super::QuarantinedLine;
use super::chain::SettledCandidate;
use super::history::BoardHistoricalGraph;
use super::viability::{NodeViability, compute_candidate_viability};
use crate::id::EventId;

pub(super) fn select_causal_chain(
    mut candidates: Vec<SettledCandidate>,
    surviving: &BoardProjection,
    history: &mut BoardHistoricalGraph,
    cyclic: &BTreeSet<EventId>,
    quarantined: &mut Vec<QuarantinedLine>,
) -> Vec<SettledCandidate> {
    if candidates.len() <= 1 || is_strictly_linear(&candidates, history) {
        return candidates;
    }

    // Broken own chain: build an O(V + E) connector-retaining induced subgraph (never collapsing
    // shared checkpoints into quadratic candidate-to-candidate edges), score only target-viable
    // nodes whose candidate targets are actually emitted on the selected predecessor chain, and
    // quarantine concurrent off-chain branches.
    let dag = build_connector_dag(&candidates, history, cyclic);
    let viable = compute_candidate_viability(&candidates, &dag, surviving, history);
    let target_refs = compute_target_refs(&candidates, &dag, &viable);
    let chosen_indices = longest_chain_indices(&candidates, &dag, &viable, &target_refs);
    let chosen_set: BTreeSet<usize> = chosen_indices.iter().copied().collect();

    let mut slots: Vec<Option<SettledCandidate>> = candidates.drain(..).map(Some).collect();
    for (idx, slot) in slots.iter_mut().enumerate() {
        if !chosen_set.contains(&idx)
            && let Some(cand) = slot.take()
        {
            quarantined.push(QuarantinedLine {
                file: cand.file,
                event_id: Some(cand.id),
                raw: cand.raw,
                reason: "concurrent broken own-chain branch quarantined to preserve causal partial order"
                    .to_owned(),
            });
        }
    }

    chosen_indices
        .into_iter()
        .filter_map(|idx| slots[idx].take())
        .collect()
}

/// O(H + N) linear-chain check: uses direct dep O(1) lookup first and incremental `known_past`
/// pruning so every historical node is expanded at most once across all consecutive pairs.
fn is_strictly_linear(candidates: &[SettledCandidate], history: &mut BoardHistoricalGraph) -> bool {
    history.ensure_settled();
    let mut known_past: BTreeSet<EventId> = BTreeSet::new();
    for idx in 1..candidates.len() {
        let prev = candidates[idx - 1].id;
        let curr = &candidates[idx];
        if curr.deps.binary_search(&prev).is_ok() {
            known_past.insert(prev);
            continue;
        }
        let mut visited: BTreeSet<EventId> = BTreeSet::new();
        let mut queue: VecDeque<EventId> = VecDeque::new();
        for &dep in &curr.deps {
            if !known_past.contains(&dep) && visited.insert(dep) {
                queue.push_back(dep);
            }
        }
        let mut found = false;
        while let Some(id) = queue.pop_front() {
            if id == prev {
                found = true;
                break;
            }
            for &parent in history.deps_slice(id) {
                if parent == prev {
                    found = true;
                    visited.insert(parent);
                    break;
                }
                if !known_past.contains(&parent) && visited.insert(parent) {
                    queue.push_back(parent);
                }
            }
            if found {
                break;
            }
        }
        if !found {
            return false;
        }
        known_past.extend(visited);
        known_past.insert(prev);
    }
    true
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum DagNodeKind {
    Candidate(usize),
    Connector,
}

pub(super) struct ConnectorDag {
    pub(super) node_ids: Vec<EventId>,
    pub(super) node_kinds: Vec<DagNodeKind>,
    pub(super) cand_node_of: BTreeMap<EventId, usize>,
    pub(super) parents: Vec<Vec<usize>>,
    pub(super) topo: Vec<usize>,
    pub(super) topo_pos: Vec<usize>,
}

fn collect_connector_nodes(
    candidates: &[SettledCandidate],
    history: &BoardHistoricalGraph,
    cyclic: &BTreeSet<EventId>,
) -> Vec<EventId> {
    let mut backward: BTreeSet<EventId> = BTreeSet::new();
    let mut bq: VecDeque<EventId> = VecDeque::new();
    for cand in candidates {
        if !cyclic.contains(&cand.id) && backward.insert(cand.id) {
            bq.push_back(cand.id);
        }
    }
    while let Some(id) = bq.pop_front() {
        for &parent in history.deps_slice(id) {
            if !cyclic.contains(&parent) && backward.insert(parent) {
                bq.push_back(parent);
            }
        }
    }

    let mut children_map: BTreeMap<EventId, Vec<EventId>> = BTreeMap::new();
    for &id in &backward {
        for &parent in history.deps_slice(id) {
            if backward.contains(&parent) {
                children_map.entry(parent).or_default().push(id);
            }
        }
    }

    let mut kept_set: BTreeSet<EventId> = BTreeSet::new();
    let mut fq: VecDeque<EventId> = VecDeque::new();
    for cand in candidates {
        if !cyclic.contains(&cand.id) && kept_set.insert(cand.id) {
            fq.push_back(cand.id);
        }
    }
    while let Some(id) = fq.pop_front() {
        if let Some(kids) = children_map.get(&id) {
            for &child in kids {
                if kept_set.insert(child) {
                    fq.push_back(child);
                }
            }
        }
    }
    kept_set.into_iter().collect()
}

fn topo_sort_dag(
    node_ids: &[EventId],
    children: &[Vec<usize>],
    mut indegree: Vec<usize>,
) -> (Vec<usize>, Vec<usize>) {
    let mut ready: BinaryHeap<Reverse<(EventId, usize)>> = BinaryHeap::new();
    for (u, &deg) in indegree.iter().enumerate() {
        if deg == 0 {
            ready.push(Reverse((node_ids[u], u)));
        }
    }
    let mut topo = Vec::with_capacity(node_ids.len());
    let mut topo_pos = vec![usize::MAX; node_ids.len()];
    while let Some(Reverse((_, u))) = ready.pop() {
        topo_pos[u] = topo.len();
        topo.push(u);
        for &v in &children[u] {
            indegree[v] -= 1;
            if indegree[v] == 0 {
                ready.push(Reverse((node_ids[v], v)));
            }
        }
    }
    (topo, topo_pos)
}

fn build_connector_dag(
    candidates: &[SettledCandidate],
    history: &mut BoardHistoricalGraph,
    cyclic: &BTreeSet<EventId>,
) -> ConnectorDag {
    history.ensure_settled();
    let cand_index_of: BTreeMap<EventId, usize> = candidates
        .iter()
        .enumerate()
        .map(|(idx, cand)| (cand.id, idx))
        .collect();
    let node_ids = collect_connector_nodes(candidates, history, cyclic);
    let node_index_of: BTreeMap<EventId, usize> = node_ids
        .iter()
        .enumerate()
        .map(|(node, &id)| (id, node))
        .collect();
    let mut node_kinds = Vec::with_capacity(node_ids.len());
    let mut cand_node_of = BTreeMap::new();
    for (node, &id) in node_ids.iter().enumerate() {
        match cand_index_of.get(&id) {
            Some(&cand_idx) => {
                node_kinds.push(DagNodeKind::Candidate(cand_idx));
                cand_node_of.insert(id, node);
            }
            None => node_kinds.push(DagNodeKind::Connector),
        }
    }

    let n = node_ids.len();
    let mut parents: Vec<Vec<usize>> = vec![Vec::new(); n];
    let mut children: Vec<Vec<usize>> = vec![Vec::new(); n];
    let mut indegree: Vec<usize> = vec![0; n];
    for (u, &id) in node_ids.iter().enumerate() {
        for &dep in history.deps_slice(id) {
            if let Some(&p) = node_index_of.get(&dep)
                && p != u
            {
                parents[u].push(p);
                children[p].push(u);
                indegree[u] += 1;
            }
        }
    }
    let (topo, topo_pos) = topo_sort_dag(&node_ids, &children, indegree);
    ConnectorDag {
        node_ids,
        node_kinds,
        cand_node_of,
        parents,
        topo,
        topo_pos,
    }
}

fn candidate_target_nodes(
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

fn compute_target_refs(
    candidates: &[SettledCandidate],
    dag: &ConnectorDag,
    viable: &[NodeViability],
) -> Vec<usize> {
    let mut refs = vec![0usize; dag.node_ids.len()];
    for (idx, cand) in candidates.iter().enumerate() {
        if viable[idx] != NodeViability::Viable {
            continue;
        }
        let targets = candidate_target_nodes(&cand.op, &dag.cand_node_of);
        for target_node in targets.into_iter().flatten() {
            refs[target_node] += 1;
        }
    }
    refs
}

fn target_emitted_on_chain(
    start: usize,
    target: usize,
    best_prev: &[Option<usize>],
    emitted: &[bool],
    topo_pos: &[usize],
) -> bool {
    if !emitted[target] {
        return false;
    }
    let target_pos = topo_pos[target];
    let mut cur = Some(start);
    while let Some(node) = cur {
        if node == target {
            return true;
        }
        if topo_pos[node] <= target_pos {
            return false;
        }
        cur = best_prev[node];
    }
    false
}

struct ChainDp {
    best_len: Vec<usize>,
    best_potential: Vec<usize>,
    best_prev: Vec<Option<usize>>,
    emitted: Vec<bool>,
}

fn longest_chain_indices(
    candidates: &[SettledCandidate],
    dag: &ConnectorDag,
    viable: &[NodeViability],
    target_refs: &[usize],
) -> Vec<usize> {
    let n = dag.node_ids.len();
    let mut dp = ChainDp {
        best_len: vec![0; n],
        best_potential: vec![0; n],
        best_prev: vec![None; n],
        emitted: vec![false; n],
    };
    let mut best_tip: Option<usize> = None;

    for &node in &dag.topo {
        let (len, potential, prev, is_emitted) = match dag.node_kinds[node] {
            DagNodeKind::Connector => best_connector_parent(node, dag, &dp),
            DagNodeKind::Candidate(idx) => {
                best_candidate_parent(node, idx, candidates, dag, viable[idx], target_refs, &dp)
            }
        };
        dp.best_len[node] = len;
        dp.best_potential[node] = potential;
        dp.best_prev[node] = prev;
        dp.emitted[node] = is_emitted;

        let tip_better = best_tip
            .is_none_or(|cur| (len, dag.node_ids[node]) > (dp.best_len[cur], dag.node_ids[cur]));
        if tip_better {
            best_tip = Some(node);
        }
    }

    let mut chosen = Vec::new();
    let mut cursor = best_tip;
    while let Some(node) = cursor {
        if let DagNodeKind::Candidate(idx) = dag.node_kinds[node] {
            chosen.push(idx);
        }
        cursor = dp.best_prev[node];
    }
    chosen.reverse();
    chosen
}

fn best_connector_parent(
    node: usize,
    dag: &ConnectorDag,
    dp: &ChainDp,
) -> (usize, usize, Option<usize>, bool) {
    let mut best_key: Option<(usize, usize, EventId)> = None;
    let mut prev: Option<usize> = None;
    for &p in &dag.parents[node] {
        let key = (dp.best_len[p], dp.best_potential[p], dag.node_ids[p]);
        if best_key.is_none_or(|cur| key > cur) {
            best_key = Some(key);
            prev = Some(p);
        }
    }
    match best_key {
        Some((len, pot, _)) => (len, pot, prev, false),
        None => (0, 0, None, false),
    }
}

fn best_candidate_parent(
    node: usize,
    idx: usize,
    candidates: &[SettledCandidate],
    dag: &ConnectorDag,
    node_viable: NodeViability,
    target_refs: &[usize],
    dp: &ChainDp,
) -> (usize, usize, Option<usize>, bool) {
    let targets = candidate_target_nodes(&candidates[idx].op, &dag.cand_node_of);
    if dag.parents[node].is_empty() {
        let ok = node_viable == NodeViability::Viable && targets.iter().all(Option::is_none);
        let gain = usize::from(ok);
        let pot = if ok { target_refs[node] } else { 0 };
        return (gain, pot, None, ok);
    }

    let mut best_key: Option<(usize, usize, usize, EventId)> = None;
    let mut chosen_prev: Option<usize> = None;
    let mut chosen_emitted = false;
    for &p in &dag.parents[node] {
        let targets_ok = targets
            .into_iter()
            .flatten()
            .all(|t| target_emitted_on_chain(p, t, &dp.best_prev, &dp.emitted, &dag.topo_pos));
        let ok = node_viable == NodeViability::Viable && targets_ok;
        let gain = usize::from(ok);
        let total = dp.best_len[p] + gain;
        let potential = dp.best_potential[p] + if ok { target_refs[node] } else { 0 };
        let key = (total, gain, potential, dag.node_ids[p]);
        if best_key.is_none_or(|cur| key > cur) {
            best_key = Some(key);
            chosen_prev = Some(p);
            chosen_emitted = ok;
        }
    }
    match best_key {
        Some((total, _, potential, _)) => (total, potential, chosen_prev, chosen_emitted),
        None => (0, 0, None, false),
    }
}
