use std::cmp::Reverse;
use std::collections::{BTreeSet, HashMap, HashSet};

use crate::id::EventId;
use crate::op::IntegerField;
use crate::state::{Issue, State};

use super::super::dag::CondensedDag;
use super::super::{Readiness, blocking};
use super::Bottleneck;

pub(super) struct RelayEdges<'a> {
    pub(super) active: Vec<&'a Issue>,
    pub(super) active_by_uid: HashMap<EventId, usize>,
    pub(super) edges: Vec<Vec<usize>>,
    active_children: Vec<Vec<usize>>,
    direct_summary: Vec<BlockerSummary>,
}

pub(super) struct RelayGraph<'a> {
    pub(super) active: Vec<&'a Issue>,
    pub(super) active_by_uid: HashMap<EventId, usize>,
    pub(super) edges: Vec<Vec<usize>>,
    pub(super) unblocks_now: Vec<usize>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BlockerSummary {
    None,
    Sole(usize),
    Many,
}

impl BlockerSummary {
    fn merge(self, other: BlockerSummary) -> BlockerSummary {
        match (self, other) {
            (BlockerSummary::None, x) | (x, BlockerSummary::None) => x,
            (BlockerSummary::Sole(a), BlockerSummary::Sole(b)) if a == b => BlockerSummary::Sole(a),
            _ => BlockerSummary::Many,
        }
    }
}

pub(super) fn build_relay_edges(state: &State) -> RelayEdges<'_> {
    let active: Vec<&Issue> = state.issues().filter(|i| !state.is_done(i)).collect();
    let real_count = active.len();
    let active_by_uid: HashMap<EventId, usize> = active
        .iter()
        .enumerate()
        .map(|(at, issue)| (issue.uid(), at))
        .collect();
    let active_children: Vec<Vec<usize>> = active
        .iter()
        .map(|issue| {
            state
                .children(issue.uid())
                .iter()
                .filter_map(|child| active_by_uid.get(child).copied())
                .collect()
        })
        .collect();
    let mut relay_of = vec![None; real_count];
    let mut node_count = real_count;
    for (at, children) in active_children.iter().enumerate() {
        if !children.is_empty() {
            relay_of[at] = Some(node_count);
            node_count += 1;
        }
    }
    let mut edges = vec![Vec::new(); node_count];
    let mut direct_summary = vec![BlockerSummary::None; real_count];
    for (v_at, issue) in active.iter().enumerate() {
        for edge in issue.deps().keys().filter(|e| blocking(e.kind())) {
            let Some(u_at) = edge
                .to()
                .id()
                .and_then(|uid| active_by_uid.get(&uid).copied())
            else {
                continue;
            };
            direct_summary[v_at] = direct_summary[v_at].merge(BlockerSummary::Sole(u_at));
            if u_at != v_at {
                edges[u_at].push(v_at);
            }
            if let Some(relay) = relay_of[v_at] {
                edges[u_at].push(relay);
            }
        }
    }
    for (p_at, children) in active_children.iter().enumerate() {
        let Some(r_p) = relay_of[p_at] else {
            continue;
        };
        let is_epic = active[p_at].issue_type() == "epic";
        for &c_at in children {
            edges[r_p].push(c_at);
            if let Some(r_c) = relay_of[c_at] {
                edges[r_p].push(r_c);
            }
            if is_epic && c_at != p_at {
                edges[c_at].push(p_at);
            }
        }
    }
    for row in &mut edges {
        row.sort_unstable();
        row.dedup();
    }
    RelayEdges {
        active,
        active_by_uid,
        edges,
        active_children,
        direct_summary,
    }
}

pub(super) fn build_relay_graph(state: &State) -> RelayGraph<'_> {
    let relay = build_relay_edges(state);
    let unblocks_now =
        compute_unblocks_now(&relay.active, &relay.active_children, &relay.direct_summary);
    RelayGraph {
        active: relay.active,
        active_by_uid: relay.active_by_uid,
        edges: relay.edges,
        unblocks_now,
    }
}

fn compute_unblocks_now(
    active: &[&Issue],
    active_children: &[Vec<usize>],
    direct_summary: &[BlockerSummary],
) -> Vec<usize> {
    let real_count = active.len();
    let dag = CondensedDag::from_adjacency(real_count, active_children);
    let mut scc_summary = vec![BlockerSummary::None; dag.scc_count()];
    for (scc_id, members) in dag.sccs().iter().enumerate() {
        let mut combined = BlockerSummary::None;
        for &node in members {
            combined = combined.merge(direct_summary[node]);
        }
        scc_summary[scc_id] = combined;
    }
    for scc_id in (0..dag.scc_count()).rev() {
        let inherited = scc_summary[scc_id];
        if inherited == BlockerSummary::None {
            continue;
        }
        for &child_scc in &dag.edges()[scc_id] {
            scc_summary[child_scc] = scc_summary[child_scc].merge(inherited);
        }
    }
    let mut unblocks_now = vec![0usize; real_count];
    for (v_at, issue) in active.iter().enumerate() {
        let mut summary = scc_summary[dag.assigned()[v_at]];
        if issue.issue_type() == "epic" {
            for &c_at in &active_children[v_at] {
                summary = summary.merge(BlockerSummary::Sole(c_at));
            }
        }
        if let BlockerSummary::Sole(u_at) = summary
            && u_at != v_at
            && let Some(slot) = unblocks_now.get_mut(u_at)
        {
            *slot += 1;
        }
    }
    unblocks_now
}

pub(super) struct DagMetrics {
    pub(super) dag: CondensedDag,
    pub(super) scc_real_counts: Vec<usize>,
    pub(super) effective_priority: Vec<IntegerField>,
    pub(super) downstream_depth: Vec<usize>,
}

pub(super) fn compute_dag_metrics(active: &[&Issue], edges: &[Vec<usize>]) -> DagMetrics {
    let real_count = active.len();
    let dag = CondensedDag::from_adjacency(edges.len(), edges);
    let scc_count = dag.scc_count();
    let scc_real_counts: Vec<usize> = dag
        .sccs()
        .iter()
        .map(|members| members.iter().filter(|&&n| n < real_count).count())
        .collect();
    let effective_priority = effective_priorities(&dag, active);
    let mut scc_depth = vec![0usize; scc_count];
    for scc in 0..scc_count {
        let mut depth = 0usize;
        for &u in &dag.sccs()[scc] {
            let weight = usize::from(u < real_count);
            for &v in &edges[u] {
                let down = dag.assigned()[v];
                if down != scc {
                    depth = depth.max(scc_depth[down].saturating_add(weight));
                }
            }
        }
        scc_depth[scc] = depth;
    }
    let downstream_depth = (0..real_count)
        .map(|n| scc_depth[dag.assigned()[n]])
        .collect();
    DagMetrics {
        dag,
        scc_real_counts,
        effective_priority,
        downstream_depth,
    }
}

pub(super) fn compute_effective_priority(
    active: &[&Issue],
    edges: &[Vec<usize>],
) -> Vec<IntegerField> {
    let dag = CondensedDag::from_adjacency(edges.len(), edges);
    effective_priorities(&dag, active)
}

fn effective_priorities(dag: &CondensedDag, active: &[&Issue]) -> Vec<IntegerField> {
    let real_count = active.len();
    let mut scc_prio: Vec<Option<IntegerField>> = dag
        .sccs()
        .iter()
        .map(|members| {
            members
                .iter()
                .filter(|&&n| n < real_count)
                .map(|&n| active[n].priority())
                .min()
        })
        .collect();
    for scc in 0..dag.scc_count() {
        for &down in &dag.edges()[scc] {
            if let Some(down_prio) = &scc_prio[down]
                && scc_prio[scc].as_ref().is_none_or(|cur| down_prio < cur)
            {
                scc_prio[scc] = Some(down_prio.clone());
            }
        }
    }
    (0..real_count)
        .map(|n| {
            scc_prio[dag.assigned()[n]]
                .clone()
                .unwrap_or_else(|| active[n].priority())
        })
        .collect()
}

pub(super) fn find_bottlenecks<'a>(
    active: &[&'a Issue],
    edges: &[Vec<usize>],
    effective_priority: &[IntegerField],
    readiness: &Readiness<'_>,
    scope: Option<&BTreeSet<EventId>>,
) -> Vec<Bottleneck<'a>> {
    let real_count = active.len();
    let mut out: Vec<Bottleneck<'a>> = Vec::new();
    for (root_at, &blocker) in active.iter().enumerate() {
        if readiness.is_blocked(blocker) || edges[root_at].is_empty() {
            continue;
        }
        let mut seen = HashSet::from([root_at]);
        let mut stack = edges[root_at].clone();
        let mut blocked: Vec<&'a Issue> = Vec::new();
        while let Some(node) = stack.pop() {
            if !seen.insert(node) {
                continue;
            }
            if node < real_count {
                let issue = active[node];
                if !readiness.is_blocked(issue) {
                    continue;
                }
                if scope.is_none_or(|allowed| allowed.contains(&issue.uid())) {
                    blocked.push(issue);
                }
            }
            stack.extend(edges[node].iter().copied());
        }
        if !blocked.is_empty() {
            blocked.sort_by(|a, b| a.key().cmp(b.key()));
            out.push(Bottleneck {
                blocker,
                effective_priority: effective_priority[root_at].clone(),
                blocked,
            });
        }
    }
    out.sort_by(|a, b| {
        (Reverse(a.blocked.len()).cmp(&Reverse(b.blocked.len())))
            .then_with(|| a.effective_priority.cmp(&b.effective_priority))
            .then_with(|| a.blocker.key().cmp(b.blocker.key()))
    });
    out
}
