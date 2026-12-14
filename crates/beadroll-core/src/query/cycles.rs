use std::collections::{BTreeSet, HashMap, HashSet};
use std::hash::Hash;

use indexmap::IndexSet;

use super::MAX_CYCLES;
use super::components::visit_components;

fn cyclic_components<N: Clone + Ord + Hash>(
    roots: impl IntoIterator<Item = N>,
    edges: &impl Fn(&N) -> Vec<N>,
) -> Vec<BTreeSet<N>> {
    let mut nodes: IndexSet<N> = roots.into_iter().collect();
    let mut adj: Vec<Vec<usize>> = Vec::with_capacity(nodes.len());
    while let Some(node) = nodes.get_index(adj.len()) {
        let children = edges(node);
        adj.push(
            children
                .into_iter()
                .map(|child| nodes.insert_full(child).0)
                .collect(),
        );
    }
    let mut out = Vec::new();
    visit_components(nodes.len(), &adj, |members| {
        if let [only] = members
            && !adj[*only].contains(only)
        {
            return;
        }
        out.push(members.iter().map(|&i| nodes[i].clone()).collect());
    });
    out
}

pub fn find_cycles<N, F>(nodes: &[N], edges: &F) -> Vec<Vec<N>>
where
    N: Clone + Ord + Hash,
    F: Fn(&N) -> Vec<N>,
{
    let mut cycles: Vec<Vec<N>> = Vec::new();
    let mut components = cyclic_components(nodes.iter().cloned(), edges);
    while cycles.len() < MAX_CYCLES {
        let Some(mut component) = components.pop() else {
            break;
        };
        let Some(start) = component.first().cloned() else {
            continue;
        };
        let inside = |uid: &N, component: &BTreeSet<N>| -> Vec<N> {
            edges(uid)
                .into_iter()
                .filter(|to| component.contains(to))
                .collect()
        };
        let mut path = vec![start.clone()];
        let mut blocked: HashSet<N> = HashSet::from([start.clone()]);
        let mut closed: HashSet<N> = HashSet::new();
        let mut unblock_later: HashMap<N, BTreeSet<N>> = HashMap::new();
        let mut work = vec![(start.clone(), inside(&start, &component).into_iter())];
        while cycles.len() < MAX_CYCLES {
            let Some((node, children)) = work.last_mut() else {
                break;
            };
            let node = node.clone();
            if let Some(child) = children.next() {
                if child == start {
                    cycles.push(path.clone());
                    closed.extend(path.iter().cloned());
                } else if !blocked.contains(&child) {
                    path.push(child.clone());
                    blocked.insert(child.clone());
                    closed.remove(&child);
                    let next = inside(&child, &component).into_iter();
                    work.push((child, next));
                }
                continue;
            }
            work.pop();
            path.pop();
            if closed.contains(&node) {
                let mut queue = vec![node];
                while let Some(unblocked) = queue.pop() {
                    if blocked.remove(&unblocked) {
                        queue.extend(unblock_later.remove(&unblocked).unwrap_or_default());
                    }
                }
            } else {
                for to in inside(&node, &component) {
                    unblock_later.entry(to).or_default().insert(node.clone());
                }
            }
        }
        component.remove(&start);
        let within = |uid: &N| inside(uid, &component);
        components.extend(cyclic_components(component.iter().cloned(), &within));
    }
    cycles
}
