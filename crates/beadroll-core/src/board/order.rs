use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap};

use super::digest::StandInFlag;
use super::journal::SettledRecord;
use crate::id::EventId;

pub(crate) fn breakable_cyclic_stand_ins_from_records(
    records: &[(EventId, StandInFlag, &[EventId])],
) -> Vec<EventId> {
    let n = records.len();
    let index_of: BTreeMap<EventId, usize> = records
        .iter()
        .enumerate()
        .map(|(i, &(id, _, _))| (id, i))
        .collect();
    let mut in_deg = vec![0usize; n];
    let mut has_missing = vec![false; n];
    let mut dependents: Vec<Vec<usize>> = vec![Vec::new(); n];
    let mut ready = Vec::new();
    for (u, &(_, _, deps)) in records.iter().enumerate() {
        for &dep in deps {
            if let Some(&w) = index_of.get(&dep) {
                dependents[w].push(u);
                in_deg[u] += 1;
            } else {
                has_missing[u] = true;
            }
        }
        if !has_missing[u] && in_deg[u] == 0 {
            ready.push(u);
        }
    }
    let mut placed = vec![false; n];
    let mut placed_count = 0usize;
    while let Some(u) = ready.pop() {
        placed[u] = true;
        placed_count += 1;
        for &child in &dependents[u] {
            if !has_missing[child] {
                in_deg[child] = in_deg[child].saturating_sub(1);
                if in_deg[child] == 0 {
                    ready.push(child);
                }
            }
        }
    }
    if placed_count == n {
        return Vec::new();
    }
    let mut unplaced_ids = Vec::new();
    let mut is_stand_in = Vec::new();
    let mut unplaced_index: BTreeMap<EventId, usize> = BTreeMap::new();
    let mut any_stand_in = false;
    for (u, &(id, stand_in_flag, _)) in records.iter().enumerate() {
        if placed[u] {
            continue;
        }
        let stand_in = stand_in_flag == StandInFlag::StandIn;
        any_stand_in |= stand_in;
        unplaced_index.insert(id, unplaced_ids.len());
        unplaced_ids.push(id);
        is_stand_in.push(stand_in);
    }
    if !any_stand_in {
        return Vec::new();
    }
    let m = unplaced_ids.len();
    let mut adj: Vec<Vec<usize>> = vec![Vec::new(); m];
    let mut res_missing = vec![false; m];
    for (ru, &id) in unplaced_ids.iter().enumerate() {
        if let Some(&orig) = index_of.get(&id) {
            for &dep in records[orig].2 {
                if let Some(&rw) = unplaced_index.get(&dep) {
                    adj[ru].push(rw);
                } else if !index_of.contains_key(&dep) {
                    res_missing[ru] = true;
                }
            }
        }
    }
    let graph = ResidualGraph {
        unplaced_ids: &unplaced_ids,
        is_stand_in: &is_stand_in,
        adj: &adj,
        has_missing: &res_missing,
    };
    tarjan_breakable_stand_ins(&graph)
}

pub(crate) fn order_settled(settled: &mut BTreeMap<EventId, SettledRecord<'_>>) -> Vec<EventId> {
    let mut ordered = kahn_pass(settled);
    if ordered.len() == settled.len() {
        return ordered;
    }
    let placed: BTreeSet<EventId> = ordered.iter().copied().collect();
    let cyclic_stand_ins = find_breakable_cyclic_stand_ins(settled, &placed);
    if !cyclic_stand_ins.is_empty() {
        for id in cyclic_stand_ins {
            if let Some(SettledRecord::StandIn { deps, .. }) = settled.get_mut(&id) {
                *deps = Box::new([]);
            }
        }
        ordered = kahn_pass(settled);
    }
    ordered
}

struct ResidualGraph<'a> {
    unplaced_ids: &'a [EventId],
    is_stand_in: &'a [bool],
    adj: &'a [Vec<usize>],
    has_missing: &'a [bool],
}

fn find_breakable_cyclic_stand_ins(
    settled: &BTreeMap<EventId, SettledRecord<'_>>,
    placed: &BTreeSet<EventId>,
) -> Vec<EventId> {
    let mut unplaced_ids: Vec<EventId> = Vec::new();
    let mut is_stand_in: Vec<bool> = Vec::new();
    let mut index_of: BTreeMap<EventId, usize> = BTreeMap::new();
    let mut any_stand_in = false;

    for (&id, rec) in settled {
        if placed.contains(&id) {
            continue;
        }
        let idx = unplaced_ids.len();
        let stand_in = matches!(rec, SettledRecord::StandIn { .. });
        any_stand_in |= stand_in;
        unplaced_ids.push(id);
        is_stand_in.push(stand_in);
        index_of.insert(id, idx);
    }
    if !any_stand_in {
        return Vec::new();
    }

    let n = unplaced_ids.len();
    let mut adj: Vec<Vec<usize>> = vec![Vec::new(); n];
    let mut has_missing: Vec<bool> = vec![false; n];
    for (u, &id) in unplaced_ids.iter().enumerate() {
        if let Some(rec) = settled.get(&id) {
            for &dep in rec.deps() {
                if let Some(&w) = index_of.get(&dep) {
                    adj[u].push(w);
                } else if !settled.contains_key(&dep) {
                    has_missing[u] = true;
                }
            }
        }
    }

    let graph = ResidualGraph {
        unplaced_ids: &unplaced_ids,
        is_stand_in: &is_stand_in,
        adj: &adj,
        has_missing: &has_missing,
    };
    tarjan_breakable_stand_ins(&graph)
}

fn tarjan_breakable_stand_ins(graph: &ResidualGraph<'_>) -> Vec<EventId> {
    let n = graph.unplaced_ids.len();
    let mut next_index = 0usize;
    let mut indices: Vec<Option<usize>> = vec![None; n];
    let mut lowlink: Vec<usize> = vec![0; n];
    let mut on_stack: Vec<bool> = vec![false; n];
    let mut tarjan_stack: Vec<usize> = Vec::new();
    let mut scc_of: Vec<Option<usize>> = vec![None; n];
    let mut node_blocked: Vec<bool> = vec![false; n];
    let mut breakable: Vec<EventId> = Vec::new();
    let mut call_stack: Vec<(usize, usize)> = Vec::new();
    let mut next_scc = 0usize;

    for start in 0..n {
        if indices[start].is_some() {
            continue;
        }
        indices[start] = Some(next_index);
        lowlink[start] = next_index;
        next_index += 1;
        tarjan_stack.push(start);
        on_stack[start] = true;
        call_stack.push((start, 0));

        while let Some((v_ref, edge_idx)) = call_stack.last_mut() {
            let v = *v_ref;
            if *edge_idx < graph.adj[v].len() {
                let w = graph.adj[v][*edge_idx];
                *edge_idx += 1;
                if indices[w].is_none() {
                    indices[w] = Some(next_index);
                    lowlink[w] = next_index;
                    next_index += 1;
                    tarjan_stack.push(w);
                    on_stack[w] = true;
                    call_stack.push((w, 0));
                } else if on_stack[w]
                    && let Some(w_idx) = indices[w]
                {
                    lowlink[v] = lowlink[v].min(w_idx);
                }
            } else {
                call_stack.pop();
                if let Some(&(parent, _)) = call_stack.last() {
                    lowlink[parent] = lowlink[parent].min(lowlink[v]);
                }
                if Some(lowlink[v]) == indices[v] {
                    let scc_id = next_scc;
                    next_scc += 1;
                    let mut comp = Vec::new();
                    while let Some(member) = tarjan_stack.pop() {
                        on_stack[member] = false;
                        scc_of[member] = Some(scc_id);
                        comp.push(member);
                        if member == v {
                            break;
                        }
                    }
                    classify_scc(
                        graph,
                        &comp,
                        scc_id,
                        &scc_of,
                        &mut node_blocked,
                        &mut breakable,
                    );
                }
            }
        }
    }
    breakable
}

fn classify_scc(
    graph: &ResidualGraph<'_>,
    comp: &[usize],
    scc_id: usize,
    scc_of: &[Option<usize>],
    node_blocked: &mut [bool],
    breakable: &mut Vec<EventId>,
) {
    let dep_blocked = comp.iter().any(|&u| {
        graph.has_missing[u]
            || graph.adj[u]
                .iter()
                .any(|&w| scc_of[w] != Some(scc_id) && node_blocked[w])
    });
    if dep_blocked {
        for &u in comp {
            node_blocked[u] = true;
        }
        return;
    }
    if comp.len() < 2 {
        return;
    }
    let has_stand_in = comp.iter().any(|&u| graph.is_stand_in[u]);
    if !has_stand_in {
        for &u in comp {
            node_blocked[u] = true;
        }
        return;
    }

    // Provisionally clear stand-ins inside this non-blocked cyclic SCC. Only commit
    // if local Kahn places every node in `comp`; any residual Unique-only sub-cycle
    // leaves every node in this strongly connected component blocked.
    let mut local_idx: BTreeMap<usize, usize> = BTreeMap::new();
    for (i, &u) in comp.iter().enumerate() {
        local_idx.insert(u, i);
    }
    let m = comp.len();
    let mut in_deg = vec![0usize; m];
    let mut dependents: Vec<Vec<usize>> = vec![Vec::new(); m];
    let mut ready = Vec::new();
    for (i, &u) in comp.iter().enumerate() {
        if graph.is_stand_in[u] {
            ready.push(i);
            continue;
        }
        for &w in &graph.adj[u] {
            if let Some(&wi) = local_idx.get(&w) {
                dependents[wi].push(i);
                in_deg[i] += 1;
            }
        }
        if in_deg[i] == 0 {
            ready.push(i);
        }
    }
    let mut local_placed = vec![false; m];
    while let Some(i) = ready.pop() {
        local_placed[i] = true;
        for &child in &dependents[i] {
            in_deg[child] = in_deg[child].saturating_sub(1);
            if in_deg[child] == 0 {
                ready.push(child);
            }
        }
    }
    if local_placed.iter().all(|&placed| placed) {
        for &u in comp {
            if graph.is_stand_in[u] {
                breakable.push(graph.unplaced_ids[u]);
            }
        }
    } else {
        for &u in comp {
            node_blocked[u] = true;
        }
    }
}

pub(crate) fn kahn_pass(settled: &BTreeMap<EventId, SettledRecord<'_>>) -> Vec<EventId> {
    let mut in_deg: BTreeMap<EventId, usize> = BTreeMap::new();
    let mut dependents: BTreeMap<EventId, Vec<EventId>> = BTreeMap::new();
    let mut ready: BinaryHeap<Reverse<EventId>> = BinaryHeap::new();

    for (&id, rec) in settled {
        let deps = rec.deps();
        if deps.iter().any(|dep| !settled.contains_key(dep)) {
            continue;
        }
        in_deg.insert(id, deps.len());
        if deps.is_empty() {
            ready.push(Reverse(id));
        } else {
            for &dep in deps {
                dependents.entry(dep).or_default().push(id);
            }
        }
    }

    let mut ordered = Vec::with_capacity(in_deg.len());
    while let Some(Reverse(id)) = ready.pop() {
        ordered.push(id);
        if let Some(children) = dependents.get(&id) {
            for &child in children {
                if let Some(deg) = in_deg.get_mut(&child) {
                    *deg = deg.saturating_sub(1);
                    if *deg == 0 {
                        ready.push(Reverse(child));
                    }
                }
            }
        }
    }
    ordered
}
