use std::collections::{BTreeSet, VecDeque};

use super::chain::{DepCapacity, SettledCandidate};
use super::dag::{ConnectorDag, DagNodeKind, candidate_target_nodes};
use super::viability::NodeViability;
use crate::id::EventId;

const MAX_TARGET_PASSES: usize = 8;
const MAX_REQUIRED_CLOSURE: usize = 8;

#[derive(Clone, Copy, PartialEq, Eq)]
enum EmitPriority {
    LengthFirst,
    EmitFirst,
}

/// O(log N) online ancestor check in the `best_prev` forest via binary lifting.
fn target_emitted_on_chain(start: usize, target: usize, dp: &ChainDp) -> bool {
    if !dp.emitted[target] || dp.depth[start] < dp.depth[target] {
        return false;
    }
    let mut diff = dp.depth[start] - dp.depth[target];
    let mut cur = start;
    let mut bit = 0usize;
    while diff > 0 {
        if (diff & 1) != 0 {
            let Some(&next) = dp.up[cur].get(bit) else {
                return false;
            };
            cur = next;
        }
        diff >>= 1;
        bit += 1;
    }
    cur == target
}

struct ChainDp {
    best_len: Vec<usize>,
    best_potential: Vec<usize>,
    best_prev: Vec<Option<usize>>,
    emitted: Vec<bool>,
    depth: Vec<usize>,
    up: Vec<Vec<usize>>,
}

struct ChainSelection {
    chosen: Vec<usize>,
    emitted_len: usize,
    tip_id: Option<EventId>,
    emitted_nodes: BTreeSet<usize>,
}

struct DagInputs<'a> {
    candidates: &'a [SettledCandidate],
    dag: &'a ConnectorDag,
    viable: &'a [NodeViability],
    target_refs: &'a [usize],
}

fn target_closure_chain(
    req_node: usize,
    inputs: &DagInputs<'_>,
    topo_rank: &[usize],
) -> Vec<usize> {
    let mut closed = BTreeSet::new();
    let mut queue = VecDeque::from([req_node]);
    while let Some(node) = queue.pop_front() {
        if closed.len() >= MAX_REQUIRED_CLOSURE || !closed.insert(node) {
            continue;
        }
        if let DagNodeKind::Candidate(idx) = inputs.dag.node_kinds[node] {
            for target_node in
                candidate_target_nodes(&inputs.candidates[idx].op, &inputs.dag.cand_node_of)
                    .into_iter()
                    .flatten()
            {
                queue.push_back(target_node);
            }
        }
    }
    let mut chain: Vec<usize> = closed.into_iter().collect();
    chain.sort_unstable_by_key(|&node| topo_rank[node]);
    chain
}

pub(super) fn longest_chain_indices(
    candidates: &[SettledCandidate],
    dag: &ConnectorDag,
    viable: &[NodeViability],
    target_refs: &[usize],
) -> Vec<usize> {
    let inputs = DagInputs {
        candidates,
        dag,
        viable,
        target_refs,
    };
    let mut best = run_chain_dp(&inputs, &[]);
    let mut topo_rank = vec![usize::MAX; dag.node_ids.len()];
    for (pos, &node) in dag.topo.iter().enumerate() {
        topo_rank[node] = pos;
    }
    let mut unpicked_targets: Vec<(usize, EventId, usize)> = Vec::new();
    for (node, kind) in dag.node_kinds.iter().enumerate() {
        if let DagNodeKind::Candidate(idx) = *kind
            && viable[idx] == NodeViability::Viable
            && target_refs[node] > 0
            && !best.emitted_nodes.contains(&node)
        {
            unpicked_targets.push((target_refs[node], dag.node_ids[node], node));
        }
    }
    unpicked_targets.sort_unstable_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    for &(_, _, req_node) in unpicked_targets.iter().take(MAX_TARGET_PASSES) {
        let req_chain = target_closure_chain(req_node, &inputs, &topo_rank);
        let alt = run_chain_dp(&inputs, &req_chain);
        if (alt.emitted_len, alt.tip_id) > (best.emitted_len, best.tip_id) {
            best = alt;
        }
    }
    best.chosen
}

fn run_chain_dp(inputs: &DagInputs<'_>, required_chain: &[usize]) -> ChainSelection {
    let dag = inputs.dag;
    let n = dag.node_ids.len();
    let reaches_req: Vec<Vec<bool>> = required_chain
        .iter()
        .map(|&req| {
            let mut mask = vec![false; n];
            for &node in &dag.topo {
                if node == req || dag.parents[node].iter().any(|&p| mask[p]) {
                    mask[node] = true;
                }
            }
            mask
        })
        .collect();
    let mut dp = ChainDp {
        best_len: vec![0; n],
        best_potential: vec![0; n],
        best_prev: vec![None; n],
        emitted: vec![false; n],
        depth: vec![0; n],
        up: vec![Vec::new(); n],
    };
    let mut best_tip: Option<usize> = None;

    for &node in &dag.topo {
        let req_mask = required_chain
            .iter()
            .enumerate()
            .rev()
            .find(|&(k, &req)| req != node && reaches_req[k][node])
            .map(|(k, _)| reaches_req[k].as_slice());
        let priority = if required_chain.contains(&node) {
            EmitPriority::EmitFirst
        } else {
            EmitPriority::LengthFirst
        };
        let (len, potential, prev, is_emitted) = match dag.node_kinds[node] {
            DagNodeKind::Connector => best_connector_parent(node, dag, &dp, req_mask),
            DagNodeKind::Candidate(idx) => {
                best_candidate_parent(node, idx, inputs, &dp, req_mask, priority)
            }
        };
        dp.best_len[node] = len;
        dp.best_potential[node] = potential;
        dp.best_prev[node] = prev;
        dp.emitted[node] = is_emitted;
        if let Some(p) = prev {
            dp.depth[node] = dp.depth[p] + 1;
            let mut anc = p;
            let mut k = 0usize;
            dp.up[node].push(anc);
            while let Some(&next) = dp.up[anc].get(k) {
                dp.up[node].push(next);
                anc = next;
                k += 1;
            }
        }
        if required_chain.contains(&node) && !is_emitted {
            return ChainSelection {
                chosen: Vec::new(),
                emitted_len: 0,
                tip_id: None,
                emitted_nodes: BTreeSet::new(),
            };
        }
        if reaches_req.last().is_none_or(|mask| mask[node])
            && best_tip
                .is_none_or(|cur| (len, dag.node_ids[node]) > (dp.best_len[cur], dag.node_ids[cur]))
        {
            best_tip = Some(node);
        }
    }

    let mut chosen = Vec::new();
    let mut emitted_nodes = BTreeSet::new();
    let mut cursor = best_tip;
    while let Some(node) = cursor {
        if let DagNodeKind::Candidate(idx) = dag.node_kinds[node] {
            chosen.push(idx);
            if dp.emitted[node] {
                emitted_nodes.insert(node);
            }
        }
        cursor = dp.best_prev[node];
    }
    chosen.reverse();
    ChainSelection {
        chosen,
        emitted_len: best_tip.map_or(0, |tip| dp.best_len[tip]),
        tip_id: best_tip.map(|tip| dag.node_ids[tip]),
        emitted_nodes,
    }
}

fn best_connector_parent(
    node: usize,
    dag: &ConnectorDag,
    dp: &ChainDp,
    req_mask: Option<&[bool]>,
) -> (usize, usize, Option<usize>, bool) {
    let mut best_key: Option<(usize, usize, EventId)> = None;
    let mut prev: Option<usize> = None;
    for &p in &dag.parents[node] {
        if req_mask.is_some_and(|mask| !mask[p]) {
            continue;
        }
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
    inputs: &DagInputs<'_>,
    dp: &ChainDp,
    req_mask: Option<&[bool]>,
    priority: EmitPriority,
) -> (usize, usize, Option<usize>, bool) {
    let dag = inputs.dag;
    let node_viable = inputs.viable[idx];
    let targets = candidate_target_nodes(&inputs.candidates[idx].op, &dag.cand_node_of);
    if dag.parents[node].is_empty() {
        let ok = node_viable == NodeViability::Viable && targets.iter().all(Option::is_none);
        let gain = usize::from(ok);
        let pot = if ok { inputs.target_refs[node] } else { 0 };
        return (gain, pot, None, ok);
    }

    let mut best_key: Option<(usize, usize, usize, EventId)> = None;
    let mut best_total = 0usize;
    let mut best_potential = 0usize;
    let mut chosen_prev: Option<usize> = None;
    let mut chosen_emitted = false;
    for &p in &dag.parents[node] {
        if req_mask.is_some_and(|mask| !mask[p]) {
            continue;
        }
        let targets_ok = targets
            .into_iter()
            .flatten()
            .all(|t| target_emitted_on_chain(p, t, dp));
        let dep_capacity_ok =
            inputs.candidates[idx].dep_capacity == DepCapacity::Any || dp.best_len[p] == 0;
        let ok = node_viable == NodeViability::Viable && targets_ok && dep_capacity_ok;
        let gain = usize::from(ok);
        let total = dp.best_len[p] + gain;
        let potential = dp.best_potential[p] + if ok { inputs.target_refs[node] } else { 0 };
        let key = match priority {
            EmitPriority::LengthFirst => (total, gain, potential, dag.node_ids[p]),
            EmitPriority::EmitFirst => (gain, total, potential, dag.node_ids[p]),
        };
        if best_key.is_none_or(|cur| key > cur) {
            best_key = Some(key);
            best_total = total;
            best_potential = potential;
            chosen_prev = Some(p);
            chosen_emitted = ok;
        }
    }
    match best_key {
        Some(_) => (best_total, best_potential, chosen_prev, chosen_emitted),
        None => (0, 0, None, false),
    }
}
