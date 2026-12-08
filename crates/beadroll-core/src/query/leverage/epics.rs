use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};

use crate::id::EventId;
use crate::state::{Issue, State};

use super::super::Readiness;
use super::EpicProgress;
use super::graph::RelayGraph;

#[derive(Clone, Copy, Default)]
struct SubtreeTally {
    done: usize,
    total: usize,
    ready: usize,
    held: usize,
}

impl SubtreeTally {
    fn add_assign(&mut self, other: SubtreeTally) {
        self.done += other.done;
        self.total += other.total;
        self.ready += other.ready;
        self.held += other.held;
    }

    fn sub_saturating(self, other: SubtreeTally) -> SubtreeTally {
        SubtreeTally {
            done: self.done.saturating_sub(other.done),
            total: self.total.saturating_sub(other.total),
            ready: self.ready.saturating_sub(other.ready),
            held: self.held.saturating_sub(other.held),
        }
    }
}

#[derive(Clone, Copy)]
enum Decomp {
    Pure(SubtreeTally),
    Join { local: SubtreeTally, target: usize },
    Complex,
}

struct EpicSubgraph {
    children_of: Vec<Vec<usize>>,
    parents: Vec<Vec<usize>>,
    node_own: Vec<SubtreeTally>,
    processed: Vec<bool>,
    decomp: Vec<Decomp>,
    exact: Vec<Option<SubtreeTally>>,
}

impl EpicSubgraph {
    fn build(
        state: &State,
        active_epics: &[&Issue],
        readiness: &Readiness<'_>,
    ) -> (Self, HashMap<EventId, usize>) {
        let mut all: Vec<&Issue> = Vec::new();
        let mut by_uid: HashMap<EventId, usize> = HashMap::new();
        let mut stack: Vec<EventId> = active_epics.iter().map(|epic| epic.uid()).collect();
        while let Some(uid) = stack.pop() {
            if by_uid.contains_key(&uid) {
                continue;
            }
            let Some(issue) = state.issue(uid) else {
                continue;
            };
            let idx = all.len();
            all.push(issue);
            by_uid.insert(uid, idx);
            for &child in state.children(uid) {
                if !by_uid.contains_key(&child) {
                    stack.push(child);
                }
            }
        }
        let count = all.len();
        let mut children_of = vec![Vec::new(); count];
        let mut parents = vec![Vec::new(); count];
        let mut out_deg = vec![0usize; count];
        let mut node_own = Vec::with_capacity(count);
        for (p_at, issue) in all.iter().enumerate() {
            let mut own = SubtreeTally {
                total: 1,
                ..SubtreeTally::default()
            };
            if state.is_done(issue) {
                own.done = 1;
            } else if issue.claim().is_some() || !issue.provisional_claims().is_empty() {
                own.held = 1;
            } else if state.is_ready(readiness, issue) {
                own.ready = 1;
            }
            node_own.push(own);
            for child_uid in state.children(issue.uid()) {
                if let Some(&c_at) = by_uid.get(child_uid) {
                    children_of[p_at].push(c_at);
                    parents[c_at].push(p_at);
                    out_deg[p_at] += 1;
                }
            }
        }
        let mut processed = vec![false; count];
        let mut decomp = vec![Decomp::Complex; count];
        let mut queue: VecDeque<usize> = (0..count).filter(|&at| out_deg[at] == 0).collect();
        while let Some(v) = queue.pop_front() {
            processed[v] = true;
            decomp[v] = classify_node(v, &children_of, &parents, &node_own, &decomp);
            for &p in &parents[v] {
                out_deg[p] -= 1;
                if out_deg[p] == 0 {
                    queue.push_back(p);
                }
            }
        }
        let exact = (0..count)
            .map(|at| match decomp[at] {
                Decomp::Pure(tally) if processed[at] => Some(tally),
                _ => None,
            })
            .collect();
        (
            Self {
                children_of,
                parents,
                node_own,
                processed,
                decomp,
                exact,
            },
            by_uid,
        )
    }

    fn resolve(&mut self, start: usize) -> SubtreeTally {
        if let Some(done) = self.exact[start] {
            return done;
        }
        let mut spine = Vec::new();
        let mut cur = start;
        let mut tail = loop {
            if let Some(done) = self.exact[cur] {
                break done;
            }
            if self.processed[cur]
                && let Decomp::Join { local, target } = self.decomp[cur]
            {
                spine.push((cur, local, target));
                cur = target;
            } else {
                break self.scan_descendants(cur);
            }
        };
        for (parent, local, target) in spine.into_iter().rev() {
            let mut combined = local;
            combined.add_assign(self.node_own[target]);
            combined.add_assign(tail);
            self.exact[parent] = Some(combined);
            tail = combined;
        }
        tail
    }

    fn scan_descendants(&mut self, root: usize) -> SubtreeTally {
        let mut seen = HashSet::from([root]);
        let mut stack = self.children_of[root].clone();
        let mut tally = SubtreeTally::default();
        while let Some(node) = stack.pop() {
            if !seen.insert(node) {
                continue;
            }
            tally.add_assign(self.node_own[node]);
            stack.extend(self.children_of[node].iter().copied());
        }
        self.exact[root] = Some(tally);
        if !self.processed[root] {
            let mut all = tally;
            all.add_assign(self.node_own[root]);
            let mut scc = HashSet::from([root]);
            let mut queue = VecDeque::from([root]);
            while let Some(cur) = queue.pop_front() {
                for &parent in &self.parents[cur] {
                    if seen.contains(&parent) && scc.insert(parent) {
                        queue.push_back(parent);
                    }
                }
            }
            for member in scc {
                if member != root {
                    self.exact[member] = Some(all.sub_saturating(self.node_own[member]));
                }
            }
        }
        tally
    }
}

fn classify_node(
    node: usize,
    children_of: &[Vec<usize>],
    parents: &[Vec<usize>],
    node_own: &[SubtreeTally],
    decomp: &[Decomp],
) -> Decomp {
    let children = &children_of[node];
    if children.is_empty() {
        return Decomp::Pure(SubtreeTally::default());
    }
    if let [only] = children.as_slice() {
        let only = *only;
        if parents[only].len() == 1 {
            return match decomp[only] {
                Decomp::Pure(t) => {
                    let mut combined = node_own[only];
                    combined.add_assign(t);
                    Decomp::Pure(combined)
                }
                Decomp::Join { local, target } => {
                    let mut combined = node_own[only];
                    combined.add_assign(local);
                    Decomp::Join {
                        local: combined,
                        target,
                    }
                }
                Decomp::Complex => Decomp::Join {
                    local: SubtreeTally::default(),
                    target: only,
                },
            };
        }
        return Decomp::Join {
            local: SubtreeTally::default(),
            target: only,
        };
    }
    let mut local = SubtreeTally::default();
    let mut join_target: Option<usize> = None;
    for &child in children {
        if parents[child].len() == 1 {
            match decomp[child] {
                Decomp::Pure(t) => {
                    local.add_assign(node_own[child]);
                    local.add_assign(t);
                }
                Decomp::Join {
                    local: c_local,
                    target,
                } => {
                    if join_target.is_none_or(|t| t == target) {
                        join_target = Some(target);
                        local.add_assign(node_own[child]);
                        local.add_assign(c_local);
                    } else {
                        return Decomp::Complex;
                    }
                }
                Decomp::Complex => {
                    if join_target.is_none_or(|t| t == child) {
                        join_target = Some(child);
                    } else {
                        return Decomp::Complex;
                    }
                }
            }
        } else if join_target.is_none_or(|t| t == child) {
            join_target = Some(child);
        } else {
            return Decomp::Complex;
        }
    }
    match join_target {
        Some(target) => Decomp::Join { local, target },
        None => Decomp::Pure(local),
    }
}

pub(super) fn compute_epics_for(
    state: &State,
    targets: &[&Issue],
    readiness: &Readiness<'_>,
) -> Vec<EpicProgress> {
    if targets.is_empty() {
        return Vec::new();
    }
    let (mut subgraph, by_uid) = EpicSubgraph::build(state, targets, readiness);
    targets
        .iter()
        .copied()
        .filter_map(|epic| {
            let at = by_uid.get(&epic.uid()).copied()?;
            let t = subgraph.resolve(at);
            Some(EpicProgress {
                id: epic.key().to_owned(),
                uid: epic.uid(),
                title: epic.title().to_owned(),
                priority: epic.priority(),
                done: t.done,
                total: t.total,
                ready: t.ready,
                held: t.held,
                blocked: readiness.is_blocked(epic),
                closed: state.is_done(epic),
            })
        })
        .collect()
}

pub(super) fn compute_epics(
    state: &State,
    active: &[&Issue],
    readiness: &Readiness<'_>,
    scope: Option<&BTreeSet<EventId>>,
) -> Vec<EpicProgress> {
    let active_epics: Vec<&Issue> = active
        .iter()
        .copied()
        .filter(|issue| {
            issue.issue_type() == "epic"
                && scope.is_none_or(|allowed| allowed.contains(&issue.uid()))
        })
        .collect();
    let mut epics = compute_epics_for(state, &active_epics, readiness);
    epics.sort_by(|a, b| a.priority.cmp(&b.priority).then_with(|| a.id.cmp(&b.id)));
    epics
}

pub(super) fn compute_epic_remaining(
    state: &State,
    epics: &[EpicProgress],
    graph: &RelayGraph<'_>,
) -> Vec<Option<usize>> {
    let mut out = vec![None; graph.active.len()];
    if epics.is_empty() {
        return out;
    }
    let mut ordered: Vec<(EventId, usize)> = epics.iter().map(|e| (e.uid, e.remaining())).collect();
    ordered.sort_by_key(|&(_, rem)| rem);
    let mut done_visited: HashSet<EventId> = HashSet::new();
    for (epic_uid, rem) in ordered {
        let mut stack: Vec<EventId> = state.children(epic_uid).to_vec();
        while let Some(child_uid) = stack.pop() {
            if child_uid == epic_uid {
                continue;
            }
            if let Some(&at) = graph.active_by_uid.get(&child_uid) {
                if out[at].is_some() {
                    continue;
                }
                out[at] = Some(rem);
                stack.extend(state.children(child_uid).iter().copied());
            } else if done_visited.insert(child_uid) {
                stack.extend(state.children(child_uid).iter().copied());
            }
        }
    }
    out
}
