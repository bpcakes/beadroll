use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap, VecDeque};

use super::super::event::BoardOp;
use super::super::state::BoardProjection;
use super::QuarantinedLine;
use super::chain::SettledCandidate;
use super::history::BoardHistoricalGraph;
use crate::id::EventId;

pub(super) fn select_causal_chain(
    mut candidates: Vec<SettledCandidate>,
    surviving: &BoardProjection,
    history: &mut BoardHistoricalGraph,
    quarantined: &mut Vec<QuarantinedLine>,
) -> Vec<SettledCandidate> {
    if candidates.len() <= 1 || is_strictly_linear(&candidates, history) {
        return candidates;
    }

    // Broken own chain: build a transitive-reduced candidate DAG (stopping BFS at immediate
    // candidate predecessors to stay O(m) in memory), score only target-viable nodes so dead
    // branches never beat valid operations, and quarantine concurrent off-chain branches.
    let dag = build_candidate_dag(&candidates, history);
    let viable = compute_candidate_viability(&candidates, &dag, surviving, history);
    let chosen_indices = longest_chain_indices(&candidates, &dag, &viable, history);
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

fn is_strictly_linear(candidates: &[SettledCandidate], history: &mut BoardHistoricalGraph) -> bool {
    (1..candidates.len()).all(|idx| history.reaches(candidates[idx].id, candidates[idx - 1].id))
}

struct CandidateDag {
    index_of: BTreeMap<EventId, usize>,
    parents: Vec<Vec<usize>>,
    topo: Vec<usize>,
}

fn build_candidate_dag(
    candidates: &[SettledCandidate],
    history: &mut BoardHistoricalGraph,
) -> CandidateDag {
    let n = candidates.len();
    let index_of: BTreeMap<EventId, usize> = candidates
        .iter()
        .enumerate()
        .map(|(idx, cand)| (cand.id, idx))
        .collect();
    let mut parents: Vec<Vec<usize>> = vec![Vec::new(); n];
    let mut children: Vec<Vec<usize>> = vec![Vec::new(); n];
    let mut indegree: Vec<usize> = vec![0; n];

    for (j, cand_j) in candidates.iter().enumerate() {
        let mut visited = BTreeSet::new();
        let mut queue = VecDeque::new();
        for &dep in &cand_j.deps {
            if visited.insert(dep) {
                queue.push_back(dep);
            }
        }
        let mut direct_parents = BTreeSet::new();
        while let Some(id) = queue.pop_front() {
            if let Some(&i) = index_of.get(&id)
                && i != j
            {
                direct_parents.insert(i);
                continue;
            }
            for parent in history.deps_of(id) {
                if visited.insert(parent) {
                    queue.push_back(parent);
                }
            }
        }
        for i in direct_parents {
            parents[j].push(i);
            children[i].push(j);
            indegree[j] += 1;
        }
    }

    let mut ready: BinaryHeap<Reverse<(EventId, usize)>> = BinaryHeap::new();
    for (idx, &deg) in indegree.iter().enumerate() {
        if deg == 0 {
            ready.push(Reverse((candidates[idx].id, idx)));
        }
    }
    let mut topo = Vec::with_capacity(n);
    while let Some(Reverse((_, u))) = ready.pop() {
        topo.push(u);
        for &v in &children[u] {
            indegree[v] -= 1;
            if indegree[v] == 0 {
                ready.push(Reverse((candidates[v].id, v)));
            }
        }
    }
    CandidateDag {
        index_of,
        parents,
        topo,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum NodeViability {
    Viable,
    Unviable,
}

fn compute_candidate_viability(
    candidates: &[SettledCandidate],
    dag: &CandidateDag,
    surviving: &BoardProjection,
    history: &mut BoardHistoricalGraph,
) -> Vec<NodeViability> {
    let mut viable = vec![NodeViability::Unviable; candidates.len()];
    let mut viable_threads: BTreeSet<EventId> = BTreeSet::new();
    let mut viable_messages: BTreeMap<EventId, EventId> = BTreeMap::new();

    for &u in &dag.topo {
        let cand = &candidates[u];
        let ok = match &cand.op {
            BoardOp::ThreadOpen { .. } => true,
            BoardOp::MessageAdd {
                thread_uid,
                reply_to,
                ..
            } => {
                let thread_ok =
                    target_thread_viable(*thread_uid, cand.id, &viable_threads, surviving, history);
                let reply_ok = reply_to.is_none_or(|rt| {
                    target_reply_viable(
                        rt,
                        *thread_uid,
                        cand.id,
                        &viable_messages,
                        surviving,
                        history,
                    )
                });
                thread_ok && reply_ok
            }
            BoardOp::ThreadStatus { thread_uid, .. } | BoardOp::ThreadAwait { thread_uid, .. } => {
                target_thread_viable(*thread_uid, cand.id, &viable_threads, surviving, history)
            }
            BoardOp::MessageRetract { message_uid, .. } => {
                target_message_viable(*message_uid, cand.id, &viable_messages, surviving, history)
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

fn target_thread_viable(
    thread_uid: EventId,
    cand_id: EventId,
    viable_threads: &BTreeSet<EventId>,
    surviving: &BoardProjection,
    history: &mut BoardHistoricalGraph,
) -> bool {
    if !history.reaches(cand_id, thread_uid) {
        return false;
    }
    viable_threads.contains(&thread_uid)
        || (surviving.thread(thread_uid).is_some()
            && history.is_verified_surviving(thread_uid, surviving))
}

fn target_message_viable(
    msg_uid: EventId,
    cand_id: EventId,
    viable_messages: &BTreeMap<EventId, EventId>,
    surviving: &BoardProjection,
    history: &mut BoardHistoricalGraph,
) -> bool {
    if !history.reaches(cand_id, msg_uid) {
        return false;
    }
    viable_messages.contains_key(&msg_uid)
        || (surviving.message(msg_uid).is_some()
            && history.is_verified_surviving(msg_uid, surviving))
}

fn target_reply_viable(
    reply_uid: EventId,
    thread_uid: EventId,
    cand_id: EventId,
    viable_messages: &BTreeMap<EventId, EventId>,
    surviving: &BoardProjection,
    history: &mut BoardHistoricalGraph,
) -> bool {
    if !history.reaches(cand_id, reply_uid) {
        return false;
    }
    viable_messages.get(&reply_uid) == Some(&thread_uid)
        || (surviving
            .message(reply_uid)
            .is_some_and(|m| m.thread_uid == thread_uid)
            && history.is_verified_surviving(reply_uid, surviving))
}

fn candidate_targets(op: &BoardOp, index_of: &BTreeMap<EventId, usize>) -> [Option<EventId>; 2] {
    match op {
        BoardOp::ThreadOpen { .. } | BoardOp::Checkpoint => [None, None],
        BoardOp::MessageAdd {
            thread_uid,
            reply_to,
            ..
        } => [
            index_of.contains_key(thread_uid).then_some(*thread_uid),
            reply_to.filter(|rt| index_of.contains_key(rt)),
        ],
        BoardOp::ThreadStatus { thread_uid, .. } | BoardOp::ThreadAwait { thread_uid, .. } => [
            index_of.contains_key(thread_uid).then_some(*thread_uid),
            None,
        ],
        BoardOp::MessageRetract { message_uid, .. } => [
            index_of.contains_key(message_uid).then_some(*message_uid),
            None,
        ],
    }
}

fn parent_reaches_targets(
    parent_id: EventId,
    targets: [Option<EventId>; 2],
    history: &mut BoardHistoricalGraph,
) -> bool {
    targets
        .into_iter()
        .flatten()
        .all(|t| parent_id == t || history.reaches(parent_id, t))
}

fn longest_chain_indices(
    candidates: &[SettledCandidate],
    dag: &CandidateDag,
    viable: &[NodeViability],
    history: &mut BoardHistoricalGraph,
) -> Vec<usize> {
    let n = candidates.len();
    let mut best_len: Vec<usize> = vec![0; n];
    let mut best_prev: Vec<Option<usize>> = vec![None; n];
    let mut best_tip: Option<usize> = None;

    for &u in &dag.topo {
        let targets = candidate_targets(&candidates[u].op, &dag.index_of);
        let (len, prev) = if dag.parents[u].is_empty() {
            let self_ok = viable[u] == NodeViability::Viable && targets.iter().all(Option::is_none);
            (usize::from(self_ok), None)
        } else {
            best_parent_for(
                &dag.parents[u],
                &best_len,
                candidates,
                viable[u],
                targets,
                history,
            )
        };
        best_len[u] = len;
        best_prev[u] = prev;
        let tip_better = best_tip.is_none_or(|cur| {
            len > best_len[cur] || (len == best_len[cur] && candidates[u].id > candidates[cur].id)
        });
        if tip_better {
            best_tip = Some(u);
        }
    }

    let mut chosen = Vec::new();
    let mut cursor = best_tip;
    while let Some(idx) = cursor {
        chosen.push(idx);
        cursor = best_prev[idx];
    }
    chosen.reverse();
    chosen
}

fn best_parent_for(
    parents: &[usize],
    best_len: &[usize],
    candidates: &[SettledCandidate],
    node_viable: NodeViability,
    targets: [Option<EventId>; 2],
    history: &mut BoardHistoricalGraph,
) -> (usize, Option<usize>) {
    let mut best = 0usize;
    let mut prev: Option<usize> = None;
    for &p in parents {
        let gain = usize::from(
            node_viable == NodeViability::Viable
                && parent_reaches_targets(candidates[p].id, targets, history),
        );
        let total = best_len[p] + gain;
        let better = prev.is_none_or(|cur_p| {
            total > best || (total == best && candidates[p].id > candidates[cur_p].id)
        });
        if better {
            best = total;
            prev = Some(p);
        }
    }
    (best, prev)
}
