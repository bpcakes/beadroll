use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::rc::Rc;

use super::super::ancestry::StrictPastClock;
use super::super::event::BoardOp;
use super::super::state::BoardProjection;
use super::chain::SettledCandidate;
use super::dag::{ConnectorDag, DagNodeKind};
use super::history::BoardHistoricalGraph;
use crate::id::EventId;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum NodeViability {
    Viable,
    Unviable,
}

pub(super) fn compute_candidate_viability(
    candidates: &[SettledCandidate],
    dag: &ConnectorDag,
    surviving: &BoardProjection,
    history: &mut BoardHistoricalGraph,
    cyclic: &BTreeSet<EventId>,
) -> Vec<NodeViability> {
    let mut viable = vec![NodeViability::Unviable; candidates.len()];
    let mut viable_threads: BTreeSet<EventId> = BTreeSet::new();
    let mut viable_messages: BTreeMap<EventId, EventId> = BTreeMap::new();
    let surviving_clocks = if needs_surviving_clocks(candidates, dag, surviving, history) {
        Some(build_surviving_clocks(
            candidates, surviving, history, cyclic,
        ))
    } else {
        None
    };

    for &node in &dag.topo {
        let DagNodeKind::Candidate(u) = dag.node_kinds[node] else {
            continue;
        };
        let cand = &candidates[u];
        let clock = surviving_clocks
            .as_ref()
            .and_then(|map| map.get(&cand.id).map(Rc::as_ref));
        let ok = match &cand.op {
            BoardOp::ThreadOpen { .. } => true,
            BoardOp::MessageAdd {
                thread_uid,
                reply_to,
                ..
            } => {
                let thread_ok =
                    target_thread_viable(*thread_uid, clock, &viable_threads, surviving, history);
                let reply_ok = reply_to.is_none_or(|rt| {
                    target_reply_viable(
                        rt,
                        *thread_uid,
                        clock,
                        &viable_messages,
                        surviving,
                        history,
                    )
                });
                thread_ok && reply_ok
            }
            BoardOp::ThreadStatus { thread_uid, .. } | BoardOp::ThreadAwait { thread_uid, .. } => {
                target_thread_viable(*thread_uid, clock, &viable_threads, surviving, history)
            }
            BoardOp::MessageRetract { message_uid, .. } => {
                target_message_viable(*message_uid, clock, &viable_messages, surviving, history)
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

fn needs_surviving_clocks(
    candidates: &[SettledCandidate],
    dag: &ConnectorDag,
    surviving: &BoardProjection,
    history: &mut BoardHistoricalGraph,
) -> bool {
    for cand in candidates {
        let targets: [Option<EventId>; 2] = match &cand.op {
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
        };
        for target in targets.into_iter().flatten() {
            if !dag.cand_node_of.contains_key(&target)
                && surviving.ancestry().contains(target)
                && history.is_verified_surviving(target, surviving)
            {
                return true;
            }
        }
    }
    false
}

struct NonVerifiedGraph {
    node_index: BTreeMap<EventId, usize>,
    parents: Vec<Vec<usize>>,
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
    let mut queue: VecDeque<EventId> = VecDeque::new();
    for cand in candidates {
        if !cyclic.contains(&cand.id) && !node_index.contains_key(&cand.id) {
            let idx = node_index.len();
            node_index.insert(cand.id, idx);
            queue.push_back(cand.id);
        }
    }
    let init_len = node_index.len();
    let mut parents = vec![Vec::new(); init_len];
    let mut children = vec![Vec::new(); init_len];
    let mut direct_verified = vec![Vec::new(); init_len];
    let mut indegree = vec![0usize; init_len];

    while let Some(id) = queue.pop_front() {
        let Some(&u) = node_index.get(&id) else {
            continue;
        };
        let deps: Vec<EventId> = history.deps_slice(id).to_vec();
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
                let idx = node_index.len();
                node_index.insert(dep, idx);
                parents.push(Vec::new());
                children.push(Vec::new());
                direct_verified.push(Vec::new());
                indegree.push(0);
                queue.push_back(dep);
                idx
            };
            if p != u {
                parents[u].push(p);
                children[p].push(u);
                indegree[u] += 1;
            }
        }
    }
    NonVerifiedGraph {
        node_index,
        parents,
        children,
        direct_verified,
        indegree,
    }
}

/// Build exact verified-surviving coverage clocks for every candidate in a single topological pass
/// over the non-verified historical subgraph (never recursing below verified surviving nodes).
fn build_surviving_clocks(
    candidates: &[SettledCandidate],
    surviving: &BoardProjection,
    history: &mut BoardHistoricalGraph,
    cyclic: &BTreeSet<EventId>,
) -> BTreeMap<EventId, Rc<StrictPastClock>> {
    let mut graph = collect_non_verified_graph(candidates, surviving, history, cyclic);
    let n = graph.parents.len();
    let mut ready: Vec<usize> = (0..n).filter(|&u| graph.indegree[u] == 0).collect();
    let empty_clock = Rc::new(StrictPastClock::default());
    let mut clocks: Vec<Rc<StrictPastClock>> = vec![Rc::clone(&empty_clock); n];
    let ancestry = surviving.ancestry();

    while let Some(u) = ready.pop() {
        clocks[u] = combine_node_clock(
            &graph.parents[u],
            &graph.direct_verified[u],
            &clocks,
            &empty_clock,
            ancestry,
        );
        for &child in &graph.children[u] {
            graph.indegree[child] = graph.indegree[child].saturating_sub(1);
            if graph.indegree[child] == 0 {
                ready.push(child);
            }
        }
    }

    let mut out = BTreeMap::new();
    for cand in candidates {
        if let Some(&idx) = graph.node_index.get(&cand.id) {
            out.insert(cand.id, Rc::clone(&clocks[idx]));
        }
    }
    out
}

fn combine_node_clock(
    parents: &[usize],
    direct_verified: &[EventId],
    clocks: &[Rc<StrictPastClock>],
    empty_clock: &Rc<StrictPastClock>,
    ancestry: &super::super::ancestry::BoardAncestry,
) -> Rc<StrictPastClock> {
    if parents.is_empty() && direct_verified.is_empty() {
        return Rc::clone(empty_clock);
    }
    if let [only] = parents
        && direct_verified.is_empty()
    {
        return Rc::clone(&clocks[*only]);
    }
    let mut merged = match parents.first() {
        Some(&p0) => (*clocks[p0]).clone(),
        None => StrictPastClock::default(),
    };
    if let Some(&p0) = parents.first() {
        for &p in &parents[1..] {
            if !Rc::ptr_eq(&clocks[p], &clocks[p0]) {
                merged.merge_from(ancestry, &clocks[p]);
            }
        }
    }
    for &sv in direct_verified {
        merged.add_inclusive(ancestry, sv);
    }
    Rc::new(merged)
}

fn reaches_verified_surviving(
    target: EventId,
    clock: Option<&StrictPastClock>,
    surviving: &BoardProjection,
    history: &mut BoardHistoricalGraph,
) -> bool {
    let Some(clock) = clock else {
        return false;
    };
    let Some(node) = surviving.ancestry().get(target) else {
        return false;
    };
    history.is_verified_surviving(target, surviving)
        && clock.reaches_node(surviving.ancestry(), node)
}

fn target_thread_viable(
    thread_uid: EventId,
    clock: Option<&StrictPastClock>,
    viable_threads: &BTreeSet<EventId>,
    surviving: &BoardProjection,
    history: &mut BoardHistoricalGraph,
) -> bool {
    // Candidate targets are checked exactly along the chosen chain by `target_emitted_on_chain`.
    viable_threads.contains(&thread_uid)
        || (surviving.thread(thread_uid).is_some()
            && reaches_verified_surviving(thread_uid, clock, surviving, history))
}

fn target_message_viable(
    msg_uid: EventId,
    clock: Option<&StrictPastClock>,
    viable_messages: &BTreeMap<EventId, EventId>,
    surviving: &BoardProjection,
    history: &mut BoardHistoricalGraph,
) -> bool {
    viable_messages.contains_key(&msg_uid)
        || (surviving.message(msg_uid).is_some()
            && reaches_verified_surviving(msg_uid, clock, surviving, history))
}

fn target_reply_viable(
    reply_uid: EventId,
    thread_uid: EventId,
    clock: Option<&StrictPastClock>,
    viable_messages: &BTreeMap<EventId, EventId>,
    surviving: &BoardProjection,
    history: &mut BoardHistoricalGraph,
) -> bool {
    viable_messages.get(&reply_uid) == Some(&thread_uid)
        || (surviving
            .message(reply_uid)
            .is_some_and(|m| m.thread_uid == thread_uid)
            && reaches_verified_surviving(reply_uid, clock, surviving, history))
}
