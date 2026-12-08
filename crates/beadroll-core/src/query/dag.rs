use std::collections::{HashMap, HashSet};

use crate::id::EventId;
use crate::state::{Issue, State};

const UNVISITED: usize = usize::MAX;
const STRIPE_BITS: usize = 2048;
const STRIPE_WORDS: usize = STRIPE_BITS / 64;

#[derive(Clone, Debug)]
pub(crate) struct CondensedDag {
    assigned: Vec<usize>,
    sccs: Vec<Vec<usize>>,
    edges: Vec<Vec<usize>>,
    in_deg: Vec<u32>,
}

impl CondensedDag {
    pub(crate) fn from_adjacency(count: usize, adj: &[Vec<usize>]) -> CondensedDag {
        let (sccs, assigned) = tarjan_sccs(count, adj);
        let scc_count = sccs.len();
        let mut edges = vec![Vec::new(); scc_count];
        for (u, targets) in adj.iter().take(count).enumerate() {
            let from = assigned[u];
            for &v in targets {
                if let Some(&to) = assigned.get(v)
                    && from != to
                {
                    edges[from].push(to);
                }
            }
        }
        let mut in_deg = vec![0u32; scc_count];
        for row in &mut edges {
            row.sort_unstable();
            row.dedup();
            for &to in row.iter() {
                in_deg[to] += 1;
            }
        }
        CondensedDag {
            assigned,
            sccs,
            edges,
            in_deg,
        }
    }

    pub(crate) fn scc_count(&self) -> usize {
        self.sccs.len()
    }

    pub(crate) fn assigned(&self) -> &[usize] {
        &self.assigned
    }

    pub(crate) fn sccs(&self) -> &[Vec<usize>] {
        &self.sccs
    }

    pub(crate) fn edges(&self) -> &[Vec<usize>] {
        &self.edges
    }

    pub(crate) fn source_sccs(&self) -> impl Iterator<Item = usize> + '_ {
        self.in_deg
            .iter()
            .enumerate()
            .filter_map(|(scc, &deg)| (deg == 0).then_some(scc))
    }

    pub(crate) fn reachable_sums<W: Copy + Default>(
        &self,
        queries: &[usize],
        scc_weight: &[W],
        is_zero: impl Fn(&W) -> bool,
        add: impl Fn(&mut W, W),
    ) -> Vec<W> {
        self.resolve_reach(
            queries,
            scc_weight,
            is_zero,
            &add,
            |totals, chunk, bits, words, query_locals, local_tree| {
                for (slot, &q_local) in totals.iter_mut().zip(query_locals) {
                    let Some(q_local) = q_local else {
                        continue;
                    };
                    let slice = &bits[q_local * words..(q_local + 1) * words];
                    for (word_idx, &word) in slice.iter().enumerate() {
                        let mut rem = word;
                        while rem != 0 {
                            let bit = rem.trailing_zeros() as usize;
                            add(slot, local_tree[chunk[word_idx * 64 + bit]]);
                            rem &= rem - 1;
                        }
                    }
                }
            },
        )
    }

    pub(crate) fn reachable_counts(&self, queries: &[usize], scc_weight: &[usize]) -> Vec<usize> {
        self.resolve_reach(
            queries,
            scc_weight,
            |&w| w == 0,
            &|acc, v| *acc += v,
            |totals, chunk, bits, words, query_locals, local_tree| {
                let all_ones = chunk.iter().all(|&m| local_tree[m] == 1);
                for (slot, &q_local) in totals.iter_mut().zip(query_locals) {
                    let Some(q_local) = q_local else {
                        continue;
                    };
                    let slice = &bits[q_local * words..(q_local + 1) * words];
                    if all_ones {
                        *slot += slice.iter().map(|w| w.count_ones() as usize).sum::<usize>();
                    } else {
                        for (word_idx, &word) in slice.iter().enumerate() {
                            let mut rem = word;
                            while rem != 0 {
                                let bit = rem.trailing_zeros() as usize;
                                *slot += local_tree[chunk[word_idx * 64 + bit]];
                                rem &= rem - 1;
                            }
                        }
                    }
                }
            },
        )
    }

    fn resolve_reach<W: Copy + Default>(
        &self,
        queries: &[usize],
        scc_weight: &[W],
        is_zero: impl Fn(&W) -> bool,
        add: &impl Fn(&mut W, W),
        mut accumulate: impl FnMut(&mut [W], &[usize], &[u64], usize, &[Option<usize>], &[W]),
    ) -> Vec<W> {
        if queries.is_empty() {
            return Vec::new();
        }
        if queries.len() <= 2 {
            return queries
                .iter()
                .map(|&q| bfs_sum(&self.edges, q, scc_weight, add))
                .collect();
        }
        let sub = ReachableSubgraph::build(&self.edges, queries);
        let local_tree = fold_local_trees(&sub, scc_weight, add);
        let merges: Vec<usize> = (0..sub.order.len())
            .filter(|&local| sub.sub_in_deg[local] >= 2 && !is_zero(&local_tree[local]))
            .collect();
        let mut totals = init_query_totals(queries, &sub, &local_tree);
        if merges.is_empty() {
            return totals;
        }
        let query_locals: Vec<Option<usize>> = queries
            .iter()
            .map(|q| sub.local_of.get(q).copied())
            .collect();
        propagate_stripes(
            sub.order.len(),
            &sub.local_edges,
            &merges,
            |chunk, bits, words| {
                accumulate(&mut totals, chunk, bits, words, &query_locals, &local_tree);
            },
        );
        totals
    }
}

pub(crate) fn descendant_sums<W: Copy + Default>(
    state: &State,
    roots: &[EventId],
    own: impl Fn(&Issue) -> W,
    is_zero: impl Fn(&W) -> bool,
    add: impl Fn(&mut W, W),
    sub: impl Fn(W, W) -> W,
) -> Vec<W> {
    if roots.is_empty() {
        return Vec::new();
    }
    if let [only] = roots {
        return vec![single_descendant_sum(state, *only, &own, &add)];
    }
    let mut nodes: Vec<&Issue> = Vec::new();
    let mut by_uid: HashMap<EventId, usize> = HashMap::new();
    let mut stack: Vec<EventId> = roots.to_vec();
    while let Some(uid) = stack.pop() {
        if by_uid.contains_key(&uid) {
            continue;
        }
        let Some(issue) = state.issue(uid) else {
            continue;
        };
        let idx = nodes.len();
        nodes.push(issue);
        by_uid.insert(uid, idx);
        for &child in state.children(uid) {
            if !by_uid.contains_key(&child) {
                stack.push(child);
            }
        }
    }
    let mut adj = vec![Vec::new(); nodes.len()];
    let mut own_weights = Vec::with_capacity(nodes.len());
    for (at, issue) in nodes.iter().enumerate() {
        own_weights.push(own(issue));
        for child_uid in state.children(issue.uid()) {
            if let Some(&c_at) = by_uid.get(child_uid) {
                adj[at].push(c_at);
            }
        }
    }
    let dag = CondensedDag::from_adjacency(nodes.len(), &adj);
    let mut scc_weights = vec![W::default(); dag.scc_count()];
    for (scc, members) in dag.sccs().iter().enumerate() {
        for &member in members {
            add(&mut scc_weights[scc], own_weights[member]);
        }
    }
    let mut query_sccs = Vec::with_capacity(roots.len());
    let mut root_nodes = Vec::with_capacity(roots.len());
    for &uid in roots {
        match by_uid.get(&uid).copied() {
            Some(at) => {
                query_sccs.push(dag.assigned()[at]);
                root_nodes.push(Some(at));
            }
            None => {
                query_sccs.push(usize::MAX);
                root_nodes.push(None);
            }
        }
    }
    let totals = dag.reachable_sums(&query_sccs, &scc_weights, is_zero, add);
    totals
        .into_iter()
        .zip(root_nodes)
        .map(|(total, node)| match node {
            Some(at) => sub(total, own_weights[at]),
            None => W::default(),
        })
        .collect()
}

fn single_descendant_sum<W: Copy + Default>(
    state: &State,
    root: EventId,
    own: &impl Fn(&Issue) -> W,
    add: &impl Fn(&mut W, W),
) -> W {
    let mut seen = HashSet::from([root]);
    let mut stack = state.children(root).to_vec();
    let mut total = W::default();
    while let Some(uid) = stack.pop() {
        if !seen.insert(uid) {
            continue;
        }
        if let Some(issue) = state.issue(uid) {
            add(&mut total, own(issue));
            stack.extend(state.children(uid).iter().copied());
        }
    }
    total
}

fn tarjan_sccs(count: usize, adj: &[Vec<usize>]) -> (Vec<Vec<usize>>, Vec<usize>) {
    let mut index = vec![UNVISITED; count];
    let mut low = vec![UNVISITED; count];
    let mut on_stack = vec![false; count];
    let mut tarjan_stack = Vec::new();
    let mut next_index = 0usize;
    let mut sccs = Vec::new();
    let mut assigned = vec![UNVISITED; count];
    let mut work: Vec<(usize, usize)> = Vec::new();
    for root in 0..count {
        if index[root] != UNVISITED {
            continue;
        }
        index[root] = next_index;
        low[root] = next_index;
        next_index += 1;
        tarjan_stack.push(root);
        on_stack[root] = true;
        work.push((root, 0));
        while let Some(&(u, edge_idx)) = work.last() {
            if let Some(&v) = adj.get(u).and_then(|row| row.get(edge_idx)) {
                if let Some(top) = work.last_mut() {
                    top.1 += 1;
                }
                if v >= count {
                    continue;
                }
                if index[v] == UNVISITED {
                    index[v] = next_index;
                    low[v] = next_index;
                    next_index += 1;
                    tarjan_stack.push(v);
                    on_stack[v] = true;
                    work.push((v, 0));
                } else if on_stack[v] {
                    low[u] = low[u].min(index[v]);
                }
                continue;
            }
            work.pop();
            if let Some(&(parent, _)) = work.last() {
                low[parent] = low[parent].min(low[u]);
            }
            if low[u] == index[u] {
                let scc_id = sccs.len();
                let mut members = Vec::new();
                while let Some(member) = tarjan_stack.pop() {
                    on_stack[member] = false;
                    assigned[member] = scc_id;
                    members.push(member);
                    if member == u {
                        break;
                    }
                }
                sccs.push(members);
            }
        }
    }
    (sccs, assigned)
}

struct ReachableSubgraph {
    order: Vec<usize>,
    local_of: HashMap<usize, usize>,
    local_edges: Vec<Vec<usize>>,
    sub_in_deg: Vec<u32>,
}

impl ReachableSubgraph {
    fn build(edges: &[Vec<usize>], queries: &[usize]) -> ReachableSubgraph {
        let mut seen: HashSet<usize> = HashSet::new();
        let mut order: Vec<usize> = Vec::new();
        for &start in queries {
            if start >= edges.len() || !seen.insert(start) {
                continue;
            }
            let mut stack = vec![(start, 0usize)];
            while let Some((node, next)) = stack.last_mut() {
                let cur = *node;
                if let Some(&child) = edges[cur].get(*next) {
                    *next += 1;
                    if child < edges.len() && seen.insert(child) {
                        stack.push((child, 0));
                    }
                } else {
                    order.push(cur);
                    stack.pop();
                }
            }
        }
        let sub_len = order.len();
        let local_of: HashMap<usize, usize> = order
            .iter()
            .enumerate()
            .map(|(local, &scc)| (scc, local))
            .collect();
        let mut local_edges = vec![Vec::new(); sub_len];
        let mut sub_in_deg = vec![0u32; sub_len];
        for (local, &scc) in order.iter().enumerate() {
            for &child in &edges[scc] {
                if let Some(&child_local) = local_of.get(&child) {
                    local_edges[local].push(child_local);
                    sub_in_deg[child_local] += 1;
                }
            }
        }
        ReachableSubgraph {
            order,
            local_of,
            local_edges,
            sub_in_deg,
        }
    }
}

fn fold_local_trees<W: Copy + Default>(
    sub: &ReachableSubgraph,
    scc_weight: &[W],
    add: &impl Fn(&mut W, W),
) -> Vec<W> {
    let mut local_tree: Vec<W> = sub
        .order
        .iter()
        .map(|&scc| scc_weight.get(scc).copied().unwrap_or_default())
        .collect();
    for local in 0..sub.order.len() {
        for &child_local in &sub.local_edges[local] {
            if sub.sub_in_deg[child_local] == 1 {
                let weight = local_tree[child_local];
                add(&mut local_tree[local], weight);
            }
        }
    }
    local_tree
}

fn init_query_totals<W: Copy + Default>(
    queries: &[usize],
    sub: &ReachableSubgraph,
    local_tree: &[W],
) -> Vec<W> {
    queries
        .iter()
        .map(|q| match sub.local_of.get(q).copied() {
            Some(local) if sub.sub_in_deg[local] <= 1 => local_tree[local],
            _ => W::default(),
        })
        .collect()
}

fn propagate_stripes(
    sub_len: usize,
    local_edges: &[Vec<usize>],
    merges: &[usize],
    mut on_chunk: impl FnMut(&[usize], &[u64], usize),
) {
    let mut bits = vec![0u64; sub_len * STRIPE_WORDS];
    for chunk in merges.chunks(STRIPE_BITS) {
        let words = chunk.len().div_ceil(64);
        bits[..sub_len * words].fill(0);
        for (bit, &m_local) in chunk.iter().enumerate() {
            bits[m_local * words + bit / 64] |= 1u64 << (bit % 64);
        }
        for (local, children) in local_edges.iter().enumerate().take(sub_len) {
            let dst = local * words;
            for &child_local in children {
                let src = child_local * words;
                for w in 0..words {
                    bits[dst + w] |= bits[src + w];
                }
            }
        }
        on_chunk(chunk, &bits, words);
    }
}

fn bfs_sum<W: Copy + Default>(
    edges: &[Vec<usize>],
    start: usize,
    scc_weight: &[W],
    add: &impl Fn(&mut W, W),
) -> W {
    if start >= edges.len() {
        return W::default();
    }
    let mut seen = HashSet::from([start]);
    let mut stack = vec![start];
    let mut total = W::default();
    while let Some(scc) = stack.pop() {
        if let Some(&weight) = scc_weight.get(scc) {
            add(&mut total, weight);
        }
        if let Some(next) = edges.get(scc) {
            for &child in next {
                if child < edges.len() && seen.insert(child) {
                    stack.push(child);
                }
            }
        }
    }
    total
}

#[cfg(test)]
mod tests;
