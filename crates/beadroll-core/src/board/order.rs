use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap};

use super::journal::SettledRecord;
use crate::id::EventId;
use crate::query::visit_components;

pub(crate) fn order_settled(settled: &mut BTreeMap<EventId, SettledRecord<'_>>) -> Vec<EventId> {
    let (ordered, remaining) = kahn_pass(settled);
    if ordered.len() == settled.len()
        || !settled
            .values()
            .any(|rec| matches!(rec, SettledRecord::StandIn { .. }))
    {
        return ordered;
    }
    let breakable = breakable_stand_ins(settled, remaining);
    if breakable.is_empty() {
        return ordered;
    }
    for id in breakable {
        if let Some(SettledRecord::StandIn { deps, .. }) = settled.get_mut(&id) {
            *deps = Box::new([]);
        }
    }
    // Newly ready IDs may sort before the ones already placed.
    kahn_pass(settled).0
}

fn breakable_stand_ins(
    settled: &BTreeMap<EventId, SettledRecord<'_>>,
    remaining: BTreeMap<EventId, usize>,
) -> Vec<EventId> {
    // Missing dependencies keep a record out of the degree map altogether.
    let pending: Vec<_> = settled
        .iter()
        .filter(|(id, _)| remaining.get(*id) != Some(&0))
        .map(|(&id, record)| (id, record))
        .collect();
    drop(remaining);
    if !pending
        .iter()
        .any(|(_, record)| matches!(record, SettledRecord::StandIn { .. }))
    {
        return Vec::new();
    }

    let n = pending.len();
    let mut adj = vec![Vec::new(); n];
    let mut blocked = vec![false; n];
    let mut stand_in_edges = Vec::new();
    for (u, &(_, record)) in pending.iter().enumerate() {
        for dep in record.deps() {
            if let Ok(v) = pending.binary_search_by_key(dep, |&(id, _)| id) {
                adj[u].push(v);
            } else if !settled.contains_key(dep) {
                blocked[u] = true;
            }
        }
        if matches!(record, SettledRecord::StandIn { .. }) {
            stand_in_edges.push((u, std::mem::take(&mut adj[u])));
        }
    }

    // A cycle surviving removal of all stand-in edges can never be broken.
    visit_components(n, &adj, |members| {
        if members.len() > 1 {
            for &u in members {
                blocked[u] = true;
            }
        }
    });
    for (u, edges) in stand_in_edges {
        adj[u] = edges;
    }

    // Tarjan visits dependencies first. A blocked dependency keeps the entire
    // component pending, including any stand-ins it contains.
    let mut breakable = Vec::new();
    visit_components(n, &adj, |members| {
        if members
            .iter()
            .any(|&u| blocked[u] || adj[u].iter().any(|&v| blocked[v]))
        {
            for &u in members {
                blocked[u] = true;
            }
        } else if members.len() > 1 {
            for &u in members {
                let (id, record) = pending[u];
                if matches!(record, SettledRecord::StandIn { .. }) {
                    breakable.push(id);
                }
            }
        }
    });
    breakable
}

fn kahn_pass(
    settled: &BTreeMap<EventId, SettledRecord<'_>>,
) -> (Vec<EventId>, BTreeMap<EventId, usize>) {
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
    (ordered, in_deg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn newly_ready_roots_sort_first_while_missing_ancestors_block_dependent_cycles() {
        let [a, b, root, c, d, e, f, missing] = [1, 2, 3, 4, 5, 6, 7, 8].map(EventId::from_u128);
        let stand_in = |deps: Vec<EventId>| SettledRecord::StandIn {
            replica: None,
            deps: deps.into_boxed_slice(),
            content_digest: [0; 32],
        };
        let mut settled = BTreeMap::from([
            (a, stand_in(vec![b])),
            (b, stand_in(vec![a, root])),
            (root, stand_in(vec![])),
            (c, stand_in(vec![d, missing])),
            (d, stand_in(vec![c])),
            (e, stand_in(vec![d, f])),
            (f, stand_in(vec![e])),
        ]);

        assert_eq!(order_settled(&mut settled), [a, b, root]);
        assert!(settled[&b].deps().is_empty());
        assert_eq!(settled[&c].deps(), &[d, missing]);
        assert_eq!(settled[&e].deps(), &[d, f]);
    }
}
