use std::collections::{BTreeMap, BTreeSet};

use crate::id::EventId;

/// Single O(V + E) iterative Tarjan SCC pass identifying every node on any cycle (self-loop
/// or strongly connected component of size >= 2) in a dependency map.
pub(super) fn cyclic_ids_from_map(
    deps_map: &BTreeMap<EventId, Box<[EventId]>>,
) -> BTreeSet<EventId> {
    let mut next_index = 0u32;
    let mut index_of: BTreeMap<EventId, u32> = BTreeMap::new();
    let mut lowlink: BTreeMap<EventId, u32> = BTreeMap::new();
    let mut on_stack: BTreeSet<EventId> = BTreeSet::new();
    let mut tarjan_stack: Vec<EventId> = Vec::new();
    let mut cyclic: BTreeSet<EventId> = BTreeSet::new();

    struct Frame {
        node: EventId,
        dep_cursor: usize,
    }
    let mut dfs: Vec<Frame> = Vec::new();

    for &start in deps_map.keys() {
        if index_of.contains_key(&start) {
            continue;
        }
        index_of.insert(start, next_index);
        lowlink.insert(start, next_index);
        next_index += 1;
        tarjan_stack.push(start);
        on_stack.insert(start);
        dfs.push(Frame {
            node: start,
            dep_cursor: 0,
        });

        while let Some(top) = dfs.last_mut() {
            let u = top.node;
            let deps = deps_map.get(&u).map_or(&[][..], Box::as_ref);
            if top.dep_cursor < deps.len() {
                let w = deps[top.dep_cursor];
                top.dep_cursor += 1;
                if w == u {
                    cyclic.insert(u);
                }
                match index_of.entry(w) {
                    std::collections::btree_map::Entry::Vacant(slot) => {
                        slot.insert(next_index);
                        lowlink.insert(w, next_index);
                        next_index += 1;
                        tarjan_stack.push(w);
                        on_stack.insert(w);
                        dfs.push(Frame {
                            node: w,
                            dep_cursor: 0,
                        });
                    }
                    std::collections::btree_map::Entry::Occupied(slot) => {
                        if on_stack.contains(&w)
                            && let Some(u_low) = lowlink.get_mut(&u)
                        {
                            *u_low = (*u_low).min(*slot.get());
                        }
                    }
                }
            } else {
                let finished = dfs.pop().map(|f| f.node);
                if let Some(v) = finished {
                    let v_low = lowlink.get(&v).copied().unwrap_or(u32::MAX);
                    if let Some(parent) = dfs.last()
                        && let Some(p_low) = lowlink.get_mut(&parent.node)
                    {
                        *p_low = (*p_low).min(v_low);
                    }
                    if index_of.get(&v).copied() == Some(v_low) {
                        let mut scc = Vec::new();
                        while let Some(member) = tarjan_stack.pop() {
                            on_stack.remove(&member);
                            scc.push(member);
                            if member == v {
                                break;
                            }
                        }
                        if scc.len() > 1 {
                            cyclic.extend(scc);
                        }
                    }
                }
            }
        }
    }
    cyclic
}

pub(super) fn intersect_dep_slices(slices: &[&[EventId]]) -> Vec<EventId> {
    let Some(&first) = slices.first() else {
        return Vec::new();
    };
    let mut common: Vec<EventId> = first.to_vec();
    for &deps in slices.iter().skip(1) {
        common.retain(|dep| deps.binary_search(dep).is_ok());
    }
    common
}

pub(super) fn reaches_in_settled(
    deps_map: &BTreeMap<EventId, Box<[EventId]>>,
    blocked_cyclic: &BTreeSet<EventId>,
    descendant: EventId,
    ancestor: EventId,
) -> bool {
    if blocked_cyclic.contains(&descendant) {
        return false;
    }
    let direct = deps_map.get(&descendant).map_or(&[][..], Box::as_ref);
    if direct.binary_search(&ancestor).is_ok() {
        return true;
    }
    let mut visited = BTreeSet::new();
    let mut queue = std::collections::VecDeque::new();
    for &dep in direct {
        if visited.insert(dep) {
            queue.push_back(dep);
        }
    }
    while let Some(id) = queue.pop_front() {
        if id == ancestor {
            return true;
        }
        if blocked_cyclic.contains(&id) {
            continue;
        }
        for &parent in deps_map.get(&id).map_or(&[][..], Box::as_ref) {
            if parent == ancestor {
                return true;
            }
            if visited.insert(parent) {
                queue.push_back(parent);
            }
        }
    }
    false
}
