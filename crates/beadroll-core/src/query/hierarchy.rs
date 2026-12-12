use std::collections::{HashMap, HashSet, VecDeque};

use crate::event::DONE;
use crate::id::EventId;
use crate::state::{Issue, State};
use crate::view::Dependents;

use super::dag::{CondensedDag, descendant_sums};
use super::{blocking, sort_for_listing};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TreeScope {
    #[default]
    Open,
    All,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TreePosition {
    Root,
    Middle,
    Last,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NodeMarker {
    Normal,
    Cycle,
    Shared,
}

#[derive(Clone, Debug)]
pub struct TreeEntry<'a> {
    pub issue: &'a Issue,
    pub parent: Option<&'a Issue>,
    pub depth: usize,
    pub position: TreePosition,
    pub marker: NodeMarker,
    pub children_done: usize,
    pub children_total: usize,
    pub open_blockers: Vec<&'a Issue>,
}

#[derive(Clone, Debug)]
pub struct HierarchyTree<'a> {
    pub roots: Vec<&'a Issue>,
    pub entries: Vec<TreeEntry<'a>>,
}

#[derive(Clone, Debug)]
pub struct IssueNeighborhood<'a> {
    pub issue: &'a Issue,
    pub ancestors: Vec<&'a Issue>,
    pub predecessors: Vec<&'a Issue>,
    pub dependents: Dependents<'a>,
    pub active_siblings: Vec<&'a Issue>,
}

impl<'a> IssueNeighborhood<'a> {
    pub fn dependents_list(&self) -> &[(&'a Issue, &'a str)] {
        self.dependents.of(self.issue).unwrap_or_default()
    }

    pub fn hydration_uids(&self) -> Vec<EventId> {
        let mut ids = Vec::new();
        let mut seen = HashSet::new();
        let mut add = |id: EventId| {
            if seen.insert(id) {
                ids.push(id);
            }
        };
        add(self.issue.uid());
        for ancestor in &self.ancestors {
            add(ancestor.uid());
        }
        for pred in &self.predecessors {
            add(pred.uid());
        }
        for &(dep, _) in self.dependents_list() {
            add(dep.uid());
        }
        ids
    }
}

impl State {
    pub fn hierarchy_tree(
        &self,
        root: Option<EventId>,
        scope: TreeScope,
        max_depth: Option<usize>,
    ) -> HierarchyTree<'_> {
        let bridges = (scope == TreeScope::Open).then(|| open_bridge_set(self));
        let roots: Vec<&Issue> = match root {
            Some(uid) => self.issue(uid).into_iter().collect(),
            None => root_issues(self, scope, bridges.as_ref()),
        };
        let mut raw = Vec::new();
        let mut expanded: HashMap<EventId, usize> = HashMap::new();
        for &r in &roots {
            walk_root(
                self,
                r,
                scope,
                bridges.as_ref(),
                max_depth,
                &mut expanded,
                &mut raw,
            );
        }
        let progress_uids = unique_uids_with_children(self, &raw);
        let counts = descendant_sums(
            self,
            &progress_uids,
            |issue| (usize::from(self.is_done(issue)), 1usize),
            |&(done, total)| done == 0 && total == 0,
            |acc, v| {
                acc.0 += v.0;
                acc.1 += v.1;
            },
            |a, b| (a.0.saturating_sub(b.0), a.1.saturating_sub(b.1)),
        );
        let progress_by_uid: HashMap<EventId, (usize, usize)> =
            progress_uids.into_iter().zip(counts).collect();
        let shown_open = unique_open_issues(self, &raw);
        let lists = if shown_open.is_empty() {
            None
        } else if root.is_some() || max_depth.is_some() {
            Some(self.blocker_lists_for(&shown_open))
        } else {
            Some(self.blocker_lists())
        };
        let entries = raw
            .into_iter()
            .map(|entry| {
                let uid = entry.issue.uid();
                let (children_done, children_total) =
                    progress_by_uid.get(&uid).copied().unwrap_or((0, 0));
                let open_blockers = if self.is_done(entry.issue) {
                    Vec::new()
                } else {
                    lists
                        .as_ref()
                        .map_or_else(Vec::new, |bl| bl.of(entry.issue))
                };
                TreeEntry {
                    issue: entry.issue,
                    parent: entry.parent,
                    depth: entry.depth,
                    position: entry.position,
                    marker: entry.marker,
                    children_done,
                    children_total,
                    open_blockers,
                }
            })
            .collect();
        HierarchyTree { roots, entries }
    }

    pub fn ancestors<'s>(&'s self, start: &'s Issue) -> Vec<&'s Issue> {
        let mut out = Vec::new();
        let mut seen = HashSet::from([start.uid()]);
        let mut queue = self.parents_of(start);
        while let Some(parent) = queue.pop() {
            if !seen.insert(parent.uid()) {
                continue;
            }
            out.push(parent);
            queue.extend(self.parents_of(parent));
        }
        out
    }

    pub fn active_siblings(&self, issue: &Issue) -> Vec<&Issue> {
        let mut seen = HashSet::from([issue.uid()]);
        let mut siblings = Vec::new();
        for parent in self.parents_of(issue) {
            for &child_uid in self.children(parent.uid()) {
                if !seen.insert(child_uid) {
                    continue;
                }
                let Some(child) = self.issue(child_uid) else {
                    continue;
                };
                if !self.is_done(child) && child.is_held() {
                    siblings.push(child);
                }
            }
        }
        siblings.sort_by(|a, b| a.key().cmp(b.key()));
        siblings
    }

    pub fn contested_descendants(&self, is_foreign: impl Fn(&str) -> bool) -> HashSet<EventId> {
        let foreign_held: Vec<EventId> = self
            .issues()
            .filter(|i| !self.is_done(i))
            .filter(|issue| issue.active_holders().any(|h| is_foreign(h.owner)))
            .map(Issue::uid)
            .collect();
        if foreign_held.is_empty() {
            return HashSet::new();
        }
        let mut stack: Vec<EventId> = foreign_held
            .iter()
            .copied()
            .filter(|uid| self.issue(*uid).is_some_and(|i| i.issue_type() == "epic"))
            .chain(
                self.ancestor_epics_of(&foreign_held)
                    .into_iter()
                    .map(Issue::uid),
            )
            .collect();
        let mut excluded = HashSet::new();
        while let Some(uid) = stack.pop() {
            if !excluded.insert(uid) {
                continue;
            }
            stack.extend(self.children(uid).iter().copied());
        }
        excluded
    }

    pub fn issue_neighborhood<'s>(&'s self, issue: &'s Issue) -> IssueNeighborhood<'s> {
        let ancestors = self.ancestors(issue);
        let mut predecessors: Vec<&Issue> = issue
            .deps()
            .keys()
            .filter(|e| blocking(e.kind()))
            .filter_map(|e| self.target(e.to()))
            .collect();
        let mut seen_parents = HashSet::from([issue.uid()]);
        let mut parent_queue = self.parents_of(issue);
        while let Some(parent) = parent_queue.pop() {
            if !seen_parents.insert(parent.uid()) || self.is_done(parent) {
                continue;
            }
            predecessors.extend(
                parent
                    .deps()
                    .keys()
                    .filter(|e| blocking(e.kind()))
                    .filter_map(|e| self.target(e.to())),
            );
            parent_queue.extend(self.parents_of(parent));
        }
        if issue.issue_type() == "epic" {
            predecessors.extend(
                self.children(issue.uid())
                    .iter()
                    .filter_map(|&uid| self.issue(uid)),
            );
        }
        predecessors.extend(self.open_blockers(issue));
        predecessors.sort_by(|a, b| a.key().cmp(b.key()));
        predecessors.dedup_by_key(|i| i.uid());
        let dependents = self.dependents_of([issue]);
        let active_siblings = self.active_siblings(issue);
        IssueNeighborhood {
            issue,
            ancestors,
            predecessors,
            dependents,
            active_siblings,
        }
    }

    pub fn needs_acceptance_criteria(&self, issue: &Issue) -> bool {
        !DONE.contains(&issue.status()) && matches!(issue.issue_type(), "task" | "bug" | "feature")
    }
}

struct RawEntry<'a> {
    issue: &'a Issue,
    parent: Option<&'a Issue>,
    depth: usize,
    position: TreePosition,
    marker: NodeMarker,
}

enum WalkStep<'a> {
    Enter {
        issue: &'a Issue,
        parent: Option<&'a Issue>,
        depth: usize,
        position: TreePosition,
    },
    Exit(EventId),
}

fn walk_root<'a>(
    st: &'a State,
    root: &'a Issue,
    scope: TreeScope,
    bridges: Option<&HashSet<EventId>>,
    max_depth: Option<usize>,
    expanded: &mut HashMap<EventId, usize>,
    out: &mut Vec<RawEntry<'a>>,
) {
    let mut trail = HashSet::new();
    let mut stack = vec![WalkStep::Enter {
        issue: root,
        parent: None,
        depth: 0,
        position: TreePosition::Root,
    }];
    while let Some(step) = stack.pop() {
        match step {
            WalkStep::Exit(uid) => {
                trail.remove(&uid);
            }
            WalkStep::Enter {
                issue,
                parent,
                depth,
                position,
            } => {
                let uid = issue.uid();
                let remaining = max_depth.map_or(usize::MAX, |cap| cap.saturating_sub(depth));
                let marker = if trail.contains(&uid) {
                    NodeMarker::Cycle
                } else if expanded.get(&uid).is_some_and(|&prev| prev >= remaining) {
                    NodeMarker::Shared
                } else {
                    NodeMarker::Normal
                };
                out.push(RawEntry {
                    issue,
                    parent,
                    depth,
                    position,
                    marker,
                });
                if marker != NodeMarker::Normal {
                    continue;
                }
                if remaining == 0 {
                    expanded.insert(uid, 0);
                    continue;
                }
                let children = visible_children(st, uid, scope, bridges);
                if children.is_empty() {
                    expanded.insert(uid, usize::MAX);
                    continue;
                }
                expanded.insert(uid, remaining);
                trail.insert(uid);
                stack.push(WalkStep::Exit(uid));
                let last = children.len().saturating_sub(1);
                for (index, child) in children.into_iter().enumerate().rev() {
                    let pos = if index == last {
                        TreePosition::Last
                    } else {
                        TreePosition::Middle
                    };
                    stack.push(WalkStep::Enter {
                        issue: child,
                        parent: Some(issue),
                        depth: depth + 1,
                        position: pos,
                    });
                }
            }
        }
    }
}

fn unique_uids_with_children(st: &State, entries: &[RawEntry<'_>]) -> Vec<EventId> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for entry in entries {
        let uid = entry.issue.uid();
        if !st.children(uid).is_empty() && seen.insert(uid) {
            out.push(uid);
        }
    }
    out
}

fn unique_open_issues<'a>(st: &'a State, entries: &[RawEntry<'a>]) -> Vec<&'a Issue> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for entry in entries {
        if !st.is_done(entry.issue) && seen.insert(entry.issue.uid()) {
            out.push(entry.issue);
        }
    }
    out
}

fn open_bridge_set(st: &State) -> HashSet<EventId> {
    let mut visible = HashSet::new();
    let mut queue: VecDeque<&Issue> = VecDeque::new();
    for issue in st.issues() {
        if !st.is_done(issue) && visible.insert(issue.uid()) {
            queue.push_back(issue);
        }
    }
    while let Some(issue) = queue.pop_front() {
        for parent in st.parents_of(issue) {
            if visible.insert(parent.uid()) {
                queue.push_back(parent);
            }
        }
    }
    visible
}

fn is_tree_visible(
    st: &State,
    issue: &Issue,
    scope: TreeScope,
    bridges: Option<&HashSet<EventId>>,
) -> bool {
    scope == TreeScope::All
        || !st.is_done(issue)
        || bridges.is_some_and(|set| set.contains(&issue.uid()))
}

fn root_issues<'a>(
    st: &'a State,
    scope: TreeScope,
    bridges: Option<&HashSet<EventId>>,
) -> Vec<&'a Issue> {
    let mut visible: Vec<&Issue> = st
        .issues()
        .filter(|i| is_tree_visible(st, i, scope, bridges))
        .collect();
    sort_for_listing(&mut visible);
    let rank: HashMap<EventId, usize> = visible
        .iter()
        .enumerate()
        .map(|(at, issue)| (issue.uid(), at))
        .collect();
    let mut roots: Vec<&Issue> = visible
        .iter()
        .copied()
        .filter(|i| !st.parents_of(i).iter().any(|p| rank.contains_key(&p.uid())))
        .collect();
    let mut covered = HashSet::new();
    for &root in &roots {
        mark_reachable(st, root.uid(), &rank, &mut covered);
    }
    if covered.len() < visible.len() {
        roots.extend(source_cycle_roots(st, &visible, &covered));
    }
    roots
}

fn source_cycle_roots<'a>(
    st: &'a State,
    visible: &[&'a Issue],
    covered: &HashSet<EventId>,
) -> Vec<&'a Issue> {
    let uncovered: Vec<&'a Issue> = visible
        .iter()
        .copied()
        .filter(|issue| !covered.contains(&issue.uid()))
        .collect();
    let local: HashMap<EventId, usize> = uncovered
        .iter()
        .enumerate()
        .map(|(at, issue)| (issue.uid(), at))
        .collect();
    let edges: Vec<Vec<usize>> = uncovered
        .iter()
        .map(|issue| {
            st.children(issue.uid())
                .iter()
                .filter_map(|child| local.get(child).copied())
                .collect()
        })
        .collect();
    let dag = CondensedDag::from_adjacency(uncovered.len(), &edges);
    let mut chosen: Vec<usize> = dag
        .source_sccs()
        .filter_map(|scc| dag.sccs()[scc].iter().copied().min())
        .collect();
    chosen.sort_unstable();
    chosen.into_iter().map(|idx| uncovered[idx]).collect()
}

fn mark_reachable(
    st: &State,
    start: EventId,
    visible: &HashMap<EventId, usize>,
    covered: &mut HashSet<EventId>,
) {
    if !covered.insert(start) {
        return;
    }
    let mut queue = VecDeque::from([start]);
    while let Some(uid) = queue.pop_front() {
        for &child in st.children(uid) {
            if visible.contains_key(&child) && covered.insert(child) {
                queue.push_back(child);
            }
        }
    }
}

fn visible_children<'a>(
    st: &'a State,
    uid: EventId,
    scope: TreeScope,
    bridges: Option<&HashSet<EventId>>,
) -> Vec<&'a Issue> {
    let mut children: Vec<&Issue> = st
        .children(uid)
        .iter()
        .filter_map(|child| st.issue(*child))
        .filter(|child| is_tree_visible(st, child, scope, bridges))
        .collect();
    sort_for_listing(&mut children);
    children
}

#[cfg(test)]
mod tests;
