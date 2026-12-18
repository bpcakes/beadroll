use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap, VecDeque};

use super::super::event::BoardOp;
use super::super::state::BoardProjection;
use super::QuarantinedLine;
use super::chain::SettledCandidate;
use super::dag_dp::longest_chain_indices;
use super::history::{BoardHistoricalGraph, CycleBarriers};
use super::viability::{NodeViability, compute_candidate_viability};
use crate::id::EventId;

pub(super) fn select_causal_chain(
    mut candidates: Vec<SettledCandidate>,
    surviving: &BoardProjection,
    history: &mut BoardHistoricalGraph,
    barriers: &CycleBarriers,
    quarantined: &mut Vec<QuarantinedLine>,
) -> Vec<SettledCandidate> {
    if candidates.len() <= 1 || is_strictly_linear(&candidates, surviving, history, barriers) {
        return candidates;
    }

    let dag = build_connector_dag(&candidates, surviving, history, barriers);
    let viable = compute_candidate_viability(&candidates, &dag, surviving, history, barriers);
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

fn is_strictly_linear(
    candidates: &[SettledCandidate],
    surviving: &BoardProjection,
    history: &mut BoardHistoricalGraph,
    barriers: &CycleBarriers,
) -> bool {
    history.ensure_settled();
    let mut known_past: BTreeSet<EventId> = BTreeSet::new();
    for idx in 1..candidates.len() {
        let prev = candidates[idx - 1].id;
        let curr = &candidates[idx];
        let direct = history.traversable_deps(curr.id, surviving, barriers);
        if direct.binary_search(&prev).is_ok() {
            known_past.insert(prev);
            continue;
        }
        let mut visited: BTreeSet<EventId> = BTreeSet::new();
        let mut queue: VecDeque<EventId> = VecDeque::new();
        for &dep in direct.as_ref() {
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
            for &parent in history.traversable_deps(id, surviving, barriers).as_ref() {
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
}

fn collect_connector_nodes(
    candidates: &[SettledCandidate],
    surviving: &BoardProjection,
    history: &BoardHistoricalGraph,
    barriers: &CycleBarriers,
) -> Vec<EventId> {
    let mut backward: BTreeSet<EventId> = BTreeSet::new();
    let mut bq: VecDeque<EventId> = VecDeque::new();
    for cand in candidates {
        if !barriers.is_blocked(cand.id) && backward.insert(cand.id) {
            bq.push_back(cand.id);
        }
    }
    while let Some(id) = bq.pop_front() {
        for &parent in history.traversable_deps(id, surviving, barriers).as_ref() {
            if !barriers.is_blocked(parent) && backward.insert(parent) {
                bq.push_back(parent);
            }
        }
    }

    let mut children_map: BTreeMap<EventId, Vec<EventId>> = BTreeMap::new();
    for &id in &backward {
        for &parent in history.traversable_deps(id, surviving, barriers).as_ref() {
            if backward.contains(&parent) {
                children_map.entry(parent).or_default().push(id);
            }
        }
    }

    let mut kept_set: BTreeSet<EventId> = BTreeSet::new();
    let mut fq: VecDeque<EventId> = VecDeque::new();
    for cand in candidates {
        if !barriers.is_blocked(cand.id) && kept_set.insert(cand.id) {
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
) -> Vec<usize> {
    let mut ready: BinaryHeap<Reverse<(EventId, usize)>> = BinaryHeap::new();
    for (u, &deg) in indegree.iter().enumerate() {
        if deg == 0 {
            ready.push(Reverse((node_ids[u], u)));
        }
    }
    let mut topo = Vec::with_capacity(node_ids.len());
    while let Some(Reverse((_, u))) = ready.pop() {
        topo.push(u);
        for &v in &children[u] {
            indegree[v] -= 1;
            if indegree[v] == 0 {
                ready.push(Reverse((node_ids[v], v)));
            }
        }
    }
    topo
}

fn build_connector_dag(
    candidates: &[SettledCandidate],
    surviving: &BoardProjection,
    history: &mut BoardHistoricalGraph,
    barriers: &CycleBarriers,
) -> ConnectorDag {
    history.ensure_settled();
    let cand_index_of: BTreeMap<EventId, usize> = candidates
        .iter()
        .enumerate()
        .map(|(idx, cand)| (cand.id, idx))
        .collect();
    let node_ids = collect_connector_nodes(candidates, surviving, history, barriers);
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
        for &dep in history.traversable_deps(id, surviving, barriers).as_ref() {
            if let Some(&p) = node_index_of.get(&dep)
                && p != u
            {
                parents[u].push(p);
                children[p].push(u);
                indegree[u] += 1;
            }
        }
    }
    let topo = topo_sort_dag(&node_ids, &children, indegree);
    ConnectorDag {
        node_ids,
        node_kinds,
        cand_node_of,
        parents,
        topo,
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
        for target_node in candidate_target_nodes(&cand.op, &dag.cand_node_of)
            .into_iter()
            .flatten()
        {
            refs[target_node] += 1;
        }
    }
    refs
}
