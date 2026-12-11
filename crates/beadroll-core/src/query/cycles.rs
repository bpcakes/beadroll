use std::collections::{BTreeSet, HashMap, HashSet};
use std::hash::Hash;

use super::MAX_CYCLES;

pub(crate) fn strongly_connected<N, F>(nodes: &[N], edges: &F) -> Vec<Vec<N>>
where
    N: Clone + Ord + Hash,
    F: Fn(&N) -> Vec<N>,
{
    let mut index: HashMap<N, usize> = HashMap::new();
    let mut low: HashMap<N, usize> = HashMap::new();
    let (mut on_stack, mut stack, mut out) = (HashSet::new(), Vec::new(), Vec::new());
    for root in nodes {
        if index.contains_key(root) {
            continue;
        }
        let mut work = vec![(root.clone(), edges(root).into_iter())];
        index.insert(root.clone(), index.len());
        low.insert(root.clone(), index.len() - 1);
        stack.push(root.clone());
        on_stack.insert(root.clone());
        while let Some((node, children)) = work.last_mut() {
            let node = node.clone();
            if let Some(child) = children.next() {
                if !index.contains_key(&child) {
                    let at = index.len();
                    index.insert(child.clone(), at);
                    low.insert(child.clone(), at);
                    stack.push(child.clone());
                    on_stack.insert(child.clone());
                    let next = edges(&child).into_iter();
                    work.push((child, next));
                } else if on_stack.contains(&child) {
                    let reached = index.get(&child).copied().unwrap_or(usize::MAX);
                    if let Some(own) = low.get_mut(&node) {
                        *own = (*own).min(reached);
                    }
                }
                continue;
            }
            work.pop();
            let node_low = low.get(&node).copied().unwrap_or(usize::MAX);
            if let Some((parent, _)) = work.last()
                && let Some(parent_low) = low.get_mut(parent)
            {
                *parent_low = (*parent_low).min(node_low);
            }
            if Some(&node_low) == index.get(&node) {
                let mut component = Vec::new();
                while let Some(member) = stack.pop() {
                    on_stack.remove(&member);
                    let last = member == node;
                    component.push(member);
                    if last {
                        break;
                    }
                }
                if component.len() > 1 || edges(&node).contains(&node) {
                    component.sort();
                    out.push(component);
                }
            }
        }
    }
    out
}

pub fn find_cycles<N, F>(nodes: &[N], edges: &F) -> Vec<Vec<N>>
where
    N: Clone + Ord + Hash,
    F: Fn(&N) -> Vec<N>,
{
    let mut cycles: Vec<Vec<N>> = Vec::new();
    let mut components = strongly_connected(nodes, edges);
    while cycles.len() < MAX_CYCLES {
        let Some(component) = components.pop() else {
            break;
        };
        let mut component: BTreeSet<N> = component.into_iter().collect();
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
        let remaining: Vec<N> = component.iter().cloned().collect();
        let within = |uid: &N| inside(uid, &component);
        components.extend(strongly_connected(&remaining, &within));
    }
    cycles
}
