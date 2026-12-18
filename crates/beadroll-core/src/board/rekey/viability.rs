mod bitset;

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, VecDeque};

use super::super::event::BoardOp;
use super::super::state::BoardProjection;
use super::chain::{DepCapacity, SettledCandidate};
use super::dag::{ConnectorDag, DagNodeKind};
use super::history::{BoardHistoricalGraph, CycleBarriers};
use crate::id::EventId;
use bitset::{
    MAX_BITSET_TARGETS, MAX_TRACKED_INDIRECT_TARGETS, TARGET_WORDS, TargetBits, TrackedTarget,
    run_bitset_batch,
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum NodeViability {
    Viable,
    Unviable,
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

pub(super) struct NonVerifiedGraph {
    pub(super) node_index: BTreeMap<EventId, usize>,
    pub(super) node_ids: Vec<EventId>,
    pub(super) children: Vec<Vec<usize>>,
    pub(super) direct_verified: Vec<Vec<EventId>>,
    pub(super) has_non_verified_dep: Vec<bool>,
    pub(super) topo: Vec<usize>,
}

fn collect_non_verified_graph(
    candidates: &[SettledCandidate],
    surviving: &BoardProjection,
    history: &mut BoardHistoricalGraph,
    barriers: &CycleBarriers,
) -> NonVerifiedGraph {
    history.ensure_settled();
    let mut node_index: BTreeMap<EventId, usize> = BTreeMap::new();
    let mut node_ids: Vec<EventId> = Vec::new();
    let mut queue: VecDeque<EventId> = VecDeque::new();
    for cand in candidates {
        if !barriers.is_blocked(cand.id) && !node_index.contains_key(&cand.id) {
            let idx = node_ids.len();
            node_index.insert(cand.id, idx);
            node_ids.push(cand.id);
            queue.push_back(cand.id);
        }
    }
    let init_len = node_ids.len();
    let mut children = vec![Vec::new(); init_len];
    let mut direct_verified = vec![Vec::new(); init_len];
    let mut has_non_verified_dep = vec![false; init_len];
    let mut indegree = vec![0usize; init_len];

    while let Some(id) = queue.pop_front() {
        let Some(&u) = node_index.get(&id) else {
            continue;
        };
        let deps: Vec<EventId> = history
            .traversable_deps(id, surviving, barriers)
            .into_owned();
        for dep in deps {
            if barriers.is_blocked(dep) {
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
                has_non_verified_dep.push(false);
                indegree.push(0);
                queue.push_back(dep);
                idx
            };
            if p != u {
                children[p].push(u);
                has_non_verified_dep[u] = true;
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
        has_non_verified_dep,
        topo,
    }
}

fn resolve_direct_targets(
    cand_ops: &[[Option<EventId>; 2]],
    cand_nv_idx: &[Option<usize>],
    graph: &NonVerifiedGraph,
    surviving: &BoardProjection,
    history: &BoardHistoricalGraph,
    barriers: &CycleBarriers,
    target_reached: &mut [[bool; 2]],
) {
    let ancestry = surviving.ancestry();
    for (idx, targets) in cand_ops.iter().enumerate() {
        let Some(u) = cand_nv_idx[idx] else {
            continue;
        };
        let direct_sv = &graph.direct_verified[u];
        let direct_deps = history.traversable_deps(graph.node_ids[u], surviving, barriers);
        for (slot, target_opt) in targets.iter().enumerate() {
            let Some(target) = target_opt else {
                continue;
            };
            if barriers.is_blocked(*target) {
                continue;
            }
            if direct_deps.binary_search(target).is_ok() {
                target_reached[idx][slot] = true;
                continue;
            }
            if !direct_sv.is_empty()
                && ancestry.contains(*target)
                && direct_sv
                    .iter()
                    .any(|&sv| ancestry.reaches_or_eq(sv, *target))
            {
                target_reached[idx][slot] = true;
            }
        }
    }
}

struct IndirectTargetInputs<'a> {
    candidates: &'a [SettledCandidate],
    cand_ops: &'a [[Option<EventId>; 2]],
    cand_nv_idx: &'a [Option<usize>],
    target_reached: &'a [[bool; 2]],
    node_has_sv: &'a [bool],
    graph: &'a NonVerifiedGraph,
    dag: &'a ConnectorDag,
}

fn collect_unresolved_indirect_targets(
    inputs: &IndirectTargetInputs<'_>,
    surviving: &BoardProjection,
    history: &mut BoardHistoricalGraph,
) -> Vec<TrackedTarget> {
    let mut ref_counts: BTreeMap<EventId, usize> = BTreeMap::new();
    for &node in &inputs.dag.topo {
        let DagNodeKind::Candidate(u) = inputs.dag.node_kinds[node] else {
            continue;
        };
        // Skip provably unreachable queries so impossible refs cannot exhaust the 64-batch budget.
        if inputs.candidates[u].dep_capacity == DepCapacity::ZeroDepsOnly {
            continue;
        }
        let Some(nv) = inputs.cand_nv_idx[u] else {
            continue;
        };
        if inputs.graph.direct_verified[nv].is_empty() && !inputs.graph.has_non_verified_dep[nv] {
            continue;
        }
        for (slot, target_opt) in inputs.cand_ops[u].iter().enumerate() {
            if !inputs.target_reached[u][slot]
                && let Some(target) = target_opt
            {
                let is_cand_target = inputs.dag.cand_node_of.contains_key(target);
                if !is_cand_target && !inputs.node_has_sv[nv] {
                    continue;
                }
                *ref_counts.entry(*target).or_insert(0) += 1;
            }
        }
    }
    if ref_counts.is_empty() {
        return Vec::new();
    }

    let ancestry = surviving.ancestry();
    let mut ranked: Vec<(usize, EventId, TrackedTarget)> = Vec::new();
    for (target, count) in ref_counts {
        if inputs.dag.cand_node_of.contains_key(&target) {
            ranked.push((count, target, TrackedTarget::Candidate(target)));
        } else if let Some(placed) = ancestry.get(target)
            && history.is_verified_surviving(target, surviving)
        {
            ranked.push((
                count,
                target,
                TrackedTarget::Surviving {
                    id: target,
                    chain: placed.chain,
                    pos: placed.pos,
                },
            ));
        }
    }
    ranked.sort_unstable_by_key(|&(count, id, _)| (Reverse(count), id));
    ranked.truncate(MAX_TRACKED_INDIRECT_TARGETS);
    ranked.into_iter().map(|(_, _, tracked)| tracked).collect()
}

struct BoundedReachability {
    target_reached: Vec<[bool; 2]>,
    has_verified_ancestor: Vec<bool>,
}

/// Compute bounded target reachability: exact for all direct candidate/surviving targets and for
/// up to 64 bitset batches (16,384 distinct indirect targets ranked by reachable reference count),
/// deduplicating shared clock bases and treating targets beyond the cap conservatively as unreached
/// (emission still verifies every recovered event exactly).
fn compute_bounded_reachability(
    candidates: &[SettledCandidate],
    dag: &ConnectorDag,
    surviving: &BoardProjection,
    history: &mut BoardHistoricalGraph,
    barriers: &CycleBarriers,
) -> BoundedReachability {
    let cand_ops: Vec<[Option<EventId>; 2]> =
        candidates.iter().map(|c| op_target_ids(&c.op)).collect();
    let has_any_targets = cand_ops.iter().any(|t| t[0].is_some() || t[1].is_some());
    let needs_zero_dep_check = candidates
        .iter()
        .any(|c| c.dep_capacity == DepCapacity::ZeroDepsOnly);
    let mut target_reached = vec![[false; 2]; candidates.len()];
    let mut has_verified_ancestor = vec![false; candidates.len()];
    if !has_any_targets && !needs_zero_dep_check {
        return BoundedReachability {
            target_reached,
            has_verified_ancestor,
        };
    }

    let graph = collect_non_verified_graph(candidates, surviving, history, barriers);
    let n = graph.node_ids.len();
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
    let cand_nv_idx: Vec<Option<usize>> = candidates
        .iter()
        .map(|c| graph.node_index.get(&c.id).copied())
        .collect();
    for (idx, nv_opt) in cand_nv_idx.iter().enumerate() {
        if let Some(u) = *nv_opt {
            has_verified_ancestor[idx] = node_has_sv[u];
        }
    }

    if !has_any_targets {
        return BoundedReachability {
            target_reached,
            has_verified_ancestor,
        };
    }

    resolve_direct_targets(
        &cand_ops,
        &cand_nv_idx,
        &graph,
        surviving,
        history,
        barriers,
        &mut target_reached,
    );

    let indirect_inputs = IndirectTargetInputs {
        candidates,
        cand_ops: &cand_ops,
        cand_nv_idx: &cand_nv_idx,
        target_reached: &target_reached,
        node_has_sv: &node_has_sv,
        graph: &graph,
        dag,
    };
    let targets = collect_unresolved_indirect_targets(&indirect_inputs, surviving, history);
    if targets.is_empty() {
        return BoundedReachability {
            target_reached,
            has_verified_ancestor,
        };
    }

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

    BoundedReachability {
        target_reached,
        has_verified_ancestor,
    }
}

pub(super) fn compute_candidate_viability(
    candidates: &[SettledCandidate],
    dag: &ConnectorDag,
    surviving: &BoardProjection,
    history: &mut BoardHistoricalGraph,
    barriers: &CycleBarriers,
) -> Vec<NodeViability> {
    let reach = compute_bounded_reachability(candidates, dag, surviving, history, barriers);
    let mut viable = vec![NodeViability::Unviable; candidates.len()];
    let mut viable_threads: BTreeSet<EventId> = BTreeSet::new();
    let mut viable_messages: BTreeMap<EventId, EventId> = BTreeMap::new();

    for &node in &dag.topo {
        let DagNodeKind::Candidate(u) = dag.node_kinds[node] else {
            continue;
        };
        let cand = &candidates[u];
        if cand.dep_capacity == DepCapacity::ZeroDepsOnly
            && (reach.has_verified_ancestor[u] || !matches!(cand.op, BoardOp::ThreadOpen { .. }))
        {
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
