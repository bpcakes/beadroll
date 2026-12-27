const UNVISITED: usize = usize::MAX;

/// Visits the strongly connected components of a dependency graph, dependencies first.
/// Nodes are numbered from zero to `count - 1`. Edges outside that range are ignored.
pub fn visit_components(count: usize, adj: &[Vec<usize>], mut visit: impl FnMut(&[usize])) {
    let mut index = vec![UNVISITED; count];
    let mut low = vec![UNVISITED; count];
    let mut on_stack = vec![false; count];
    let mut stack = Vec::new();
    let mut work = Vec::new();
    let mut next_index = 0;
    for root in 0..count {
        if index[root] != UNVISITED {
            continue;
        }
        work.push((root, 0, stack.len()));
        while let Some((node, edge, start)) = work.last_mut() {
            let u = *node;
            if index[u] == UNVISITED {
                index[u] = next_index;
                low[u] = next_index;
                next_index += 1;
                stack.push(u);
                on_stack[u] = true;
            }
            if let Some(&v) = adj.get(u).and_then(|row| row.get(*edge)) {
                *edge += 1;
                if v >= count {
                    continue;
                }
                if index[v] == UNVISITED {
                    work.push((v, 0, stack.len()));
                } else if on_stack[v] {
                    low[u] = low[u].min(index[v]);
                }
                continue;
            }
            if low[u] == index[u] {
                // Tarjan emits a component in stack-pop order.
                let members = &mut stack[*start..];
                members.reverse();
                for &member in members.iter() {
                    on_stack[member] = false;
                }
                visit(members);
                stack.truncate(*start);
            }
            work.pop();
            if let Some(&(parent, _, _)) = work.last() {
                low[parent] = low[parent].min(low[u]);
            }
        }
    }
}
