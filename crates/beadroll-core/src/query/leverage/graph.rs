use std::collections::{HashMap, HashSet};

use crate::id::EventId;
use crate::op::IntegerField;
use crate::state::{Issue, State};

use super::super::{blocking, strongly_connected};
use super::BITSET_NODE_CAP;

const STRIPE_BITS: usize = 2048;
const STRIPE_WORDS: usize = STRIPE_BITS / 64;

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

pub(super) fn build_relay_graph(state: &State) -> RelayGraph<'_> {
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
    let unblocks_now = compute_unblocks_now(&active, &active_children, &direct_summary);
    RelayGraph {
        active,
        active_by_uid,
        edges,
        unblocks_now,
    }
}

fn compute_unblocks_now(
    active: &[&Issue],
    active_children: &[Vec<usize>],
    direct_summary: &[BlockerSummary],
) -> Vec<usize> {
    let real_count = active.len();
    let Condensed {
        sccs,
        assigned,
        edges: scc_children,
    } = condense_sccs(real_count, active_children);
    let mut scc_summary = vec![BlockerSummary::None; sccs.len()];
    for (scc_id, members) in sccs.iter().enumerate() {
        let mut combined = BlockerSummary::None;
        for &node in members {
            combined = combined.merge(direct_summary[node]);
        }
        scc_summary[scc_id] = combined;
    }
    let bottom_up = topo_bottom_up(sccs.len(), &scc_children);
    for &scc_id in bottom_up.iter().rev() {
        let inherited = scc_summary[scc_id];
        if inherited == BlockerSummary::None {
            continue;
        }
        for &(child_scc, _) in &scc_children[scc_id] {
            scc_summary[child_scc] = scc_summary[child_scc].merge(inherited);
        }
    }
    let mut unblocks_now = vec![0usize; real_count];
    for (v_at, issue) in active.iter().enumerate() {
        let mut summary = scc_summary[assigned[v_at]];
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
    pub(super) effective_priority: Vec<IntegerField>,
    pub(super) unblocks_transitive: Option<Vec<usize>>,
    pub(super) fallback: Option<Box<CondensedReach>>,
    pub(super) downstream_depth: Vec<usize>,
}

#[derive(Clone, Debug)]
pub(super) struct CondensedReach {
    assigned: Vec<usize>,
    scc_real_counts: Vec<usize>,
    scc_edges: Vec<Vec<usize>>,
    single_reach: Vec<Option<usize>>,
}

impl CondensedReach {
    pub(super) fn of_node(&self, node: usize) -> usize {
        let Some(&scc) = self.assigned.get(node) else {
            return 0;
        };
        let total = self
            .single_reach
            .get(scc)
            .copied()
            .flatten()
            .unwrap_or_else(|| self.bfs_scc_reach(scc));
        total.saturating_sub(1)
    }

    pub(super) fn counts_for_nodes(&self, nodes: &[usize]) -> HashMap<usize, usize> {
        let mut scc_totals: HashMap<usize, usize> = HashMap::new();
        let mut chain_next: HashMap<usize, usize> = HashMap::new();
        let mut chain_order: Vec<usize> = Vec::new();
        let mut roots: Vec<usize> = Vec::new();
        let mut seen_roots: HashSet<usize> = HashSet::new();
        for &node in nodes {
            let Some(&scc) = self.assigned.get(node) else {
                continue;
            };
            if scc_totals.contains_key(&scc) || chain_next.contains_key(&scc) {
                continue;
            }
            if let Some(known) = self.single_reach[scc] {
                scc_totals.insert(scc, known);
                continue;
            }
            let mut path = Vec::new();
            let mut cur = scc;
            while !scc_totals.contains_key(&cur)
                && !chain_next.contains_key(&cur)
                && self.single_reach[cur].is_none()
                && self.scc_edges[cur].len() == 1
            {
                let next = self.scc_edges[cur][0];
                chain_next.insert(cur, next);
                path.push(cur);
                cur = next;
            }
            if !scc_totals.contains_key(&cur) && !chain_next.contains_key(&cur) {
                if let Some(known) = self.single_reach[cur] {
                    scc_totals.insert(cur, known);
                } else if seen_roots.insert(cur) {
                    roots.push(cur);
                }
            }
            chain_order.extend(path.into_iter().rev());
        }
        if roots.len() <= 2 {
            for &root in &roots {
                scc_totals.insert(root, self.bfs_scc_reach(root));
            }
        } else {
            self.resolve_roots_by_component(&roots, &mut scc_totals);
        }
        for member in chain_order {
            if let Some(&next) = chain_next.get(&member) {
                let tail = scc_totals.get(&next).copied().unwrap_or(0);
                scc_totals.insert(member, self.scc_real_counts[member] + tail);
            }
        }
        nodes
            .iter()
            .filter_map(|&node| {
                let scc = *self.assigned.get(node)?;
                let total = scc_totals.get(&scc).copied().unwrap_or(0);
                Some((node, total.saturating_sub(1)))
            })
            .collect()
    }

    fn resolve_roots_by_component(&self, roots: &[usize], out: &mut HashMap<usize, usize>) {
        let (sub_order, local_of) = self.reachable_topo(roots);
        let sub_len = sub_order.len();
        let mut parent: Vec<usize> = (0..sub_len).collect();
        for (local, &scc) in sub_order.iter().enumerate() {
            for &child in &self.scc_edges[scc] {
                if let Some(&child_local) = local_of.get(&child) {
                    uf_union(&mut parent, local, child_local);
                }
            }
        }
        let mut comp_roots: HashMap<usize, Vec<usize>> = HashMap::new();
        for &root in roots {
            if let Some(&root_local) = local_of.get(&root) {
                let rep = uf_find(&mut parent, root_local);
                comp_roots.entry(rep).or_default().push(root);
            }
        }
        let mut comp_nodes: HashMap<usize, Vec<usize>> = HashMap::new();
        for (local, &scc) in sub_order.iter().enumerate() {
            let rep = uf_find(&mut parent, local);
            if comp_roots.get(&rep).is_some_and(|list| list.len() > 2) {
                comp_nodes.entry(rep).or_default().push(scc);
            }
        }
        for (rep, c_roots) in comp_roots {
            if c_roots.len() <= 2 {
                for root in c_roots {
                    out.insert(root, self.bfs_scc_reach(root));
                }
            } else if let Some(nodes) = comp_nodes.get(&rep) {
                self.striped_reach_component(&c_roots, nodes, out);
            }
        }
    }

    fn bfs_scc_reach(&self, start: usize) -> usize {
        let mut seen = HashSet::from([start]);
        let mut stack = vec![start];
        let mut total = 0usize;
        while let Some(scc) = stack.pop() {
            total += self.scc_real_counts.get(scc).copied().unwrap_or(0);
            if let Some(next) = self.scc_edges.get(scc) {
                for &child in next {
                    if seen.insert(child) {
                        stack.push(child);
                    }
                }
            }
        }
        total
    }

    fn striped_reach_component(
        &self,
        roots: &[usize],
        sub_order: &[usize],
        out: &mut HashMap<usize, usize>,
    ) {
        let sub_len = sub_order.len();
        let local_of: HashMap<usize, usize> = sub_order
            .iter()
            .enumerate()
            .map(|(local, &scc)| (scc, local))
            .collect();
        let mut has_parent = vec![false; sub_len];
        for &scc in sub_order {
            for &child in &self.scc_edges[scc] {
                if let Some(&child_local) = local_of.get(&child) {
                    has_parent[child_local] = true;
                }
            }
        }
        let nonzero: Vec<(usize, usize)> = sub_order
            .iter()
            .enumerate()
            .filter_map(|(local, &scc)| {
                let count = self.scc_real_counts[scc];
                (count > 0 && has_parent[local]).then_some((local, count))
            })
            .collect();
        let mut totals: Vec<usize> = roots
            .iter()
            .map(|&root| {
                local_of
                    .get(&root)
                    .filter(|&&local| !has_parent[local])
                    .map_or(0, |_| self.scc_real_counts[root])
            })
            .collect();
        if !nonzero.is_empty() {
            let mut bits = vec![0u64; sub_len * STRIPE_WORDS];
            for chunk in nonzero.chunks(STRIPE_BITS) {
                let words = chunk.len().div_ceil(64);
                bits[..sub_len * words].fill(0);
                for (bit, &(local, _)) in chunk.iter().enumerate() {
                    bits[local * words + bit / 64] |= 1u64 << (bit % 64);
                }
                for (local, &scc) in sub_order.iter().enumerate() {
                    let dst_start = local * words;
                    for &child in &self.scc_edges[scc] {
                        if let Some(&child_local) = local_of.get(&child) {
                            let src_start = child_local * words;
                            for w in 0..words {
                                bits[dst_start + w] |= bits[src_start + w];
                            }
                        }
                    }
                }
                let all_ones = chunk.iter().all(|&(_, count)| count == 1);
                for (slot, &root) in totals.iter_mut().zip(roots) {
                    let Some(&root_local) = local_of.get(&root) else {
                        continue;
                    };
                    let slice = &bits[root_local * words..(root_local + 1) * words];
                    if all_ones {
                        *slot += slice.iter().map(|w| w.count_ones() as usize).sum::<usize>();
                    } else {
                        for (word_idx, &word) in slice.iter().enumerate() {
                            let mut rem = word;
                            while rem != 0 {
                                let bit = rem.trailing_zeros() as usize;
                                *slot += chunk[word_idx * 64 + bit].1;
                                rem &= rem - 1;
                            }
                        }
                    }
                }
            }
        }
        for (&root, total) in roots.iter().zip(totals) {
            out.insert(root, total);
        }
    }

    fn reachable_topo(&self, roots: &[usize]) -> (Vec<usize>, HashMap<usize, usize>) {
        let mut seen: HashSet<usize> = HashSet::new();
        let mut order = Vec::new();
        for &start in roots {
            if !seen.insert(start) {
                continue;
            }
            let mut stack = vec![(start, 0usize)];
            while let Some((node, next)) = stack.last_mut() {
                let cur = *node;
                if let Some(&child) = self.scc_edges[cur].get(*next) {
                    *next += 1;
                    if seen.insert(child) {
                        stack.push((child, 0));
                    }
                } else {
                    order.push(cur);
                    stack.pop();
                }
            }
        }
        let local_of: HashMap<usize, usize> = order
            .iter()
            .enumerate()
            .map(|(local, &scc)| (scc, local))
            .collect();
        (order, local_of)
    }
}

struct Condensed {
    sccs: Vec<Vec<usize>>,
    assigned: Vec<usize>,
    edges: Vec<Vec<(usize, usize)>>,
}

fn condense_sccs(real_count: usize, adjacency: &[Vec<usize>]) -> Condensed {
    let count = adjacency.len();
    let nodes: Vec<usize> = (0..count).collect();
    let mut sccs = strongly_connected(&nodes, &|&at| {
        adjacency.get(at).cloned().unwrap_or_default()
    });
    let mut assigned = vec![usize::MAX; count];
    for (scc_id, members) in sccs.iter().enumerate() {
        for &node in members {
            if let Some(slot) = assigned.get_mut(node) {
                *slot = scc_id;
            }
        }
    }
    for (node, slot) in assigned.iter_mut().enumerate() {
        if *slot == usize::MAX {
            *slot = sccs.len();
            sccs.push(vec![node]);
        }
    }
    let mut edges: Vec<Vec<(usize, usize)>> = vec![Vec::new(); sccs.len()];
    for (u, targets) in adjacency.iter().enumerate() {
        let from = assigned[u];
        let weight = usize::from(u < real_count);
        for &v in targets {
            let to = assigned[v];
            if from != to {
                edges[from].push((to, weight));
            }
        }
    }
    for row in &mut edges {
        row.sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| b.1.cmp(&a.1)));
        row.dedup_by_key(|entry| entry.0);
    }
    Condensed {
        sccs,
        assigned,
        edges,
    }
}

pub(super) fn compute_dag_metrics(active: &[&Issue], edges: &[Vec<usize>]) -> DagMetrics {
    compute_dag_metrics_with_cap(active, edges, BITSET_NODE_CAP)
}

pub(super) fn compute_dag_metrics_with_cap(
    active: &[&Issue],
    edges: &[Vec<usize>],
    bitset_cap: usize,
) -> DagMetrics {
    let real_count = active.len();
    let Condensed {
        sccs,
        assigned,
        edges: scc_edges,
    } = condense_sccs(real_count, edges);
    let scc_count = sccs.len();
    let order = topo_bottom_up(scc_count, &scc_edges);
    let mut scc_prio: Vec<Option<IntegerField>> = sccs
        .iter()
        .map(|members| {
            members
                .iter()
                .filter(|&&n| n < real_count)
                .map(|&n| active[n].priority())
                .min()
        })
        .collect();
    let mut scc_depth = vec![0usize; scc_count];
    let words = if real_count <= bitset_cap {
        real_count.div_ceil(64)
    } else {
        0
    };
    let mut bits: Vec<Vec<u64>> = vec![vec![0u64; words]; if words > 0 { scc_count } else { 0 }];
    for &scc in &order {
        if words > 0 {
            for &node in &sccs[scc] {
                if node < real_count {
                    bits[scc][node / 64] |= 1u64 << (node % 64);
                }
            }
        }
        for &(down, weight) in &scc_edges[scc] {
            if let Some(down_prio) = &scc_prio[down]
                && scc_prio[scc].as_ref().is_none_or(|cur| down_prio < cur)
            {
                scc_prio[scc] = Some(down_prio.clone());
            }
            scc_depth[scc] = scc_depth[scc].max(scc_depth[down].saturating_add(weight));
            if words > 0 {
                let down_bits = bits[down].clone();
                for (dst, src) in bits[scc].iter_mut().zip(down_bits) {
                    *dst |= src;
                }
            }
        }
    }
    let effective_priority = (0..real_count)
        .map(|n| {
            scc_prio[assigned[n]]
                .clone()
                .unwrap_or_else(|| active[n].priority())
        })
        .collect();
    let downstream_depth = (0..real_count).map(|n| scc_depth[assigned[n]]).collect();
    let unblocks_transitive = (words > 0).then(|| {
        (0..real_count)
            .map(|n| {
                let reached: usize = bits[assigned[n]]
                    .iter()
                    .map(|w| w.count_ones() as usize)
                    .sum();
                reached.saturating_sub(1)
            })
            .collect()
    });
    let fallback = (words == 0)
        .then(|| build_condensed_reach(real_count, &sccs, &assigned, &scc_edges, &order));
    DagMetrics {
        effective_priority,
        unblocks_transitive,
        fallback,
        downstream_depth,
    }
}

fn build_condensed_reach(
    real_count: usize,
    sccs: &[Vec<usize>],
    assigned: &[usize],
    scc_edges: &[Vec<(usize, usize)>],
    order: &[usize],
) -> Box<CondensedReach> {
    let scc_count = sccs.len();
    let scc_real_counts: Vec<usize> = sccs
        .iter()
        .map(|members| members.iter().filter(|&&n| n < real_count).count())
        .collect();
    let plain_edges: Vec<Vec<usize>> = scc_edges
        .iter()
        .map(|row| row.iter().map(|&(to, _)| to).collect())
        .collect();
    let mut single_reach = vec![None; scc_count];
    for &scc in order {
        let own = scc_real_counts[scc];
        single_reach[scc] = match plain_edges[scc].as_slice() {
            [] => Some(own),
            [only] => single_reach[*only].map(|child| own + child),
            _ => None,
        };
    }
    Box::new(CondensedReach {
        assigned: assigned[..real_count].to_vec(),
        scc_real_counts,
        scc_edges: plain_edges,
        single_reach,
    })
}

fn topo_bottom_up(count: usize, edges: &[Vec<(usize, usize)>]) -> Vec<usize> {
    let mut state = vec![0u8; count];
    let mut order = Vec::with_capacity(count);
    for start in 0..count {
        if state[start] != 0 {
            continue;
        }
        let mut stack = vec![(start, 0usize)];
        state[start] = 1;
        while let Some((node, next)) = stack.last_mut() {
            let current = *node;
            if let Some(&(child, _)) = edges[current].get(*next) {
                *next += 1;
                if state[child] == 0 {
                    state[child] = 1;
                    stack.push((child, 0));
                }
            } else {
                state[current] = 2;
                order.push(current);
                stack.pop();
            }
        }
    }
    order
}

fn uf_find(parent: &mut [usize], mut x: usize) -> usize {
    while parent[x] != x {
        parent[x] = parent[parent[x]];
        x = parent[x];
    }
    x
}

fn uf_union(parent: &mut [usize], a: usize, b: usize) {
    let ra = uf_find(parent, a);
    let rb = uf_find(parent, b);
    if ra != rb {
        parent[rb] = ra;
    }
}
