use std::cmp::Reverse;
use std::collections::{BTreeSet, HashMap, HashSet};

use crate::event::Field;
use crate::id::EventId;
use crate::json::{Fields, Value};
use crate::op::IntegerField;
use crate::state::{Issue, State};

use super::{BlockerLists, Readiness, strongly_connected};

const BITSET_NODE_CAP: usize = 4096;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SortOrder {
    #[default]
    Priority,
    Leverage,
    Recent,
    EpicFinish,
}

impl SortOrder {
    pub const ALL: [SortOrder; 4] = [
        SortOrder::Priority,
        SortOrder::Leverage,
        SortOrder::Recent,
        SortOrder::EpicFinish,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            SortOrder::Priority => "priority",
            SortOrder::Leverage => "leverage",
            SortOrder::Recent => "recent",
            SortOrder::EpicFinish => "epic-finish",
        }
    }

    pub fn named(name: &str) -> Option<SortOrder> {
        match name {
            "priority" => Some(SortOrder::Priority),
            "leverage" => Some(SortOrder::Leverage),
            "recent" => Some(SortOrder::Recent),
            "epic-finish" | "epic_finish" => Some(SortOrder::EpicFinish),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EpicProgress {
    pub id: String,
    pub uid: EventId,
    pub title: String,
    pub priority: IntegerField,
    pub done: usize,
    pub total: usize,
    pub ready: usize,
    pub held: usize,
}

impl EpicProgress {
    pub fn remaining(&self) -> usize {
        self.total.saturating_sub(self.done)
    }

    pub fn ready_to_close(&self) -> bool {
        self.total > 0 && self.done == self.total
    }

    pub fn to_value(&self) -> Value {
        Fields::new()
            .with("id", self.id.as_str())
            .with("uid", self.uid.to_string())
            .with("title", self.title.as_str())
            .with("priority", self.priority.to_value())
            .with("done", self.done as i64)
            .with("total", self.total as i64)
            .with("remaining", self.remaining() as i64)
            .with("ready", self.ready as i64)
            .with("held", self.held as i64)
            .with("ready_to_close", self.ready_to_close())
            .into_value()
    }
}

impl From<&EpicProgress> for Value {
    fn from(progress: &EpicProgress) -> Value {
        progress.to_value()
    }
}

impl From<EpicProgress> for Value {
    fn from(progress: EpicProgress) -> Value {
        progress.to_value()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IssueLeverage {
    pub effective_priority: IntegerField,
    pub unblocks_now: usize,
    pub unblocks_transitive: usize,
    pub downstream_depth: usize,
    pub epic_remaining: Option<usize>,
}

impl IssueLeverage {
    pub fn to_value(&self) -> Value {
        Fields::new()
            .with("effective_priority", self.effective_priority.to_value())
            .with("unblocks_now", self.unblocks_now as i64)
            .with("unblocks_transitive", self.unblocks_transitive as i64)
            .with("downstream_depth", self.downstream_depth as i64)
            .with_some(
                "epic_remaining",
                self.epic_remaining.map(|n| Value::from(n as i64)),
            )
            .into_value()
    }
}

impl From<&IssueLeverage> for Value {
    fn from(leverage: &IssueLeverage) -> Value {
        leverage.to_value()
    }
}

#[derive(Clone, Debug)]
pub struct Bottleneck<'a> {
    pub blocker: &'a Issue,
    pub blocked: Vec<&'a Issue>,
}

#[derive(Clone, Debug)]
pub struct Leverage<'a> {
    readiness: Readiness<'a>,
    active: Vec<&'a Issue>,
    active_by_uid: HashMap<EventId, usize>,
    waiters: Vec<Vec<usize>>,
    effective_priority: Vec<IntegerField>,
    unblocks_now: Vec<usize>,
    unblocks_transitive: Option<Vec<usize>>,
    downstream_depth: Vec<usize>,
    epic_remaining: Vec<Option<usize>>,
    epics: Vec<EpicProgress>,
}

impl<'a> Leverage<'a> {
    pub fn of(&self, issue: &Issue) -> IssueLeverage {
        let Some(&at) = self.active_by_uid.get(&issue.uid()) else {
            return IssueLeverage {
                effective_priority: issue.priority(),
                unblocks_now: 0,
                unblocks_transitive: 0,
                downstream_depth: 0,
                epic_remaining: None,
            };
        };
        let unblocks_transitive = match &self.unblocks_transitive {
            Some(counts) => counts.get(at).copied().unwrap_or(0),
            None => self.bfs_reachable(at),
        };
        IssueLeverage {
            effective_priority: self
                .effective_priority
                .get(at)
                .cloned()
                .unwrap_or_else(|| issue.priority()),
            unblocks_now: self.unblocks_now.get(at).copied().unwrap_or(0),
            unblocks_transitive,
            downstream_depth: self.downstream_depth.get(at).copied().unwrap_or(0),
            epic_remaining: self.epic_remaining.get(at).copied().flatten(),
        }
    }

    pub fn readiness(&self) -> &Readiness<'a> {
        &self.readiness
    }

    pub fn epics(&self) -> &[EpicProgress] {
        &self.epics
    }

    pub fn sort(&self, items: &mut [&Issue], order: SortOrder) {
        match order {
            SortOrder::Priority => super::sort_for_listing(items),
            SortOrder::Recent => sort_recent(items),
            SortOrder::Leverage => {
                let metrics: HashMap<EventId, IssueLeverage> = items
                    .iter()
                    .map(|issue| (issue.uid(), self.of(issue)))
                    .collect();
                items.sort_by(|a, b| compare_leverage(a, b, &metrics));
            }
            SortOrder::EpicFinish => {
                let metrics: HashMap<EventId, IssueLeverage> = items
                    .iter()
                    .map(|issue| (issue.uid(), self.of(issue)))
                    .collect();
                items.sort_by(|a, b| {
                    let la = metrics.get(&a.uid());
                    let lb = metrics.get(&b.uid());
                    let rem_a = la.and_then(|l| l.epic_remaining).unwrap_or(usize::MAX);
                    let rem_b = lb.and_then(|l| l.epic_remaining).unwrap_or(usize::MAX);
                    rem_a
                        .cmp(&rem_b)
                        .then_with(|| compare_leverage(a, b, &metrics))
                });
            }
        }
    }

    pub fn bottlenecks(&self, scope: Option<&BTreeSet<EventId>>) -> Vec<Bottleneck<'a>> {
        let mut out: Vec<Bottleneck<'a>> = Vec::new();
        for (root_at, &blocker) in self.active.iter().enumerate() {
            if self.readiness.is_blocked(blocker) || self.waiters[root_at].is_empty() {
                continue;
            }
            let mut seen = HashSet::from([root_at]);
            let mut stack = self.waiters[root_at].clone();
            let mut blocked: Vec<&'a Issue> = Vec::new();
            while let Some(node) = stack.pop() {
                if !seen.insert(node) {
                    continue;
                }
                let issue = self.active[node];
                if !self.readiness.is_blocked(issue) {
                    continue;
                }
                if scope.is_none_or(|allowed| allowed.contains(&issue.uid())) {
                    blocked.push(issue);
                }
                stack.extend(self.waiters[node].iter().copied());
            }
            if !blocked.is_empty() {
                blocked.sort_by(|a, b| a.key().cmp(b.key()));
                out.push(Bottleneck { blocker, blocked });
            }
        }
        out.sort_by(|a, b| {
            (Reverse(a.blocked.len()).cmp(&Reverse(b.blocked.len())))
                .then_with(|| {
                    self.of(a.blocker)
                        .effective_priority
                        .cmp(&self.of(b.blocker).effective_priority)
                })
                .then_with(|| a.blocker.key().cmp(b.blocker.key()))
        });
        out
    }

    fn bfs_reachable(&self, start: usize) -> usize {
        let mut seen = HashSet::from([start]);
        let mut stack = self.waiters.get(start).cloned().unwrap_or_default();
        while let Some(node) = stack.pop() {
            if seen.insert(node)
                && let Some(next) = self.waiters.get(node)
            {
                stack.extend(next.iter().copied());
            }
        }
        seen.len().saturating_sub(1)
    }
}

pub fn sort_recent(items: &mut [&Issue]) {
    items.sort_by(|a, b| {
        (Reverse(a.updated_at()).cmp(&Reverse(b.updated_at())))
            .then_with(|| a.priority().cmp(&b.priority()))
            .then_with(|| a.key().cmp(b.key()))
    });
}

fn compare_leverage(
    a: &Issue,
    b: &Issue,
    metrics: &HashMap<EventId, IssueLeverage>,
) -> std::cmp::Ordering {
    let la = metrics.get(&a.uid());
    let lb = metrics.get(&b.uid());
    let eff_a = la.map_or_else(|| a.priority(), |l| l.effective_priority.clone());
    let eff_b = lb.map_or_else(|| b.priority(), |l| l.effective_priority.clone());
    let now_a = la.map_or(0, |l| l.unblocks_now);
    let now_b = lb.map_or(0, |l| l.unblocks_now);
    let trans_a = la.map_or(0, |l| l.unblocks_transitive);
    let trans_b = lb.map_or(0, |l| l.unblocks_transitive);
    let depth_a = la.map_or(0, |l| l.downstream_depth);
    let depth_b = lb.map_or(0, |l| l.downstream_depth);
    eff_a
        .cmp(&eff_b)
        .then_with(|| Reverse(now_a).cmp(&Reverse(now_b)))
        .then_with(|| Reverse(trans_a).cmp(&Reverse(trans_b)))
        .then_with(|| Reverse(depth_a).cmp(&Reverse(depth_b)))
        .then_with(|| a.priority().cmp(&b.priority()))
        .then_with(|| created(a).cmp(created(b)))
        .then_with(|| a.key().cmp(b.key()))
}

fn created(issue: &Issue) -> &str {
    (issue.get(Field::CreatedAt))
        .and_then(Value::as_str)
        .unwrap_or_default()
}

struct GraphBuild<'a> {
    active: Vec<&'a Issue>,
    active_by_uid: HashMap<EventId, usize>,
    waiters: Vec<Vec<usize>>,
    unblocks_now: Vec<usize>,
}

fn build_waiter_graph<'a>(state: &'a State, lists: &BlockerLists<'a>) -> GraphBuild<'a> {
    let active: Vec<&Issue> = state.issues().filter(|i| !state.is_done(i)).collect();
    let active_by_uid: HashMap<EventId, usize> = active
        .iter()
        .enumerate()
        .map(|(at, issue)| (issue.uid(), at))
        .collect();
    let mut waiters = vec![Vec::new(); active.len()];
    let mut unblocks_now = vec![0usize; active.len()];
    for (v_at, issue) in active.iter().enumerate() {
        let blockers = lists.of(issue);
        let active_blockers: Vec<usize> = blockers
            .iter()
            .filter_map(|b| active_by_uid.get(&b.uid()).copied())
            .filter(|&u_at| u_at != v_at)
            .collect();
        if active_blockers.len() == 1
            && blockers.len() == 1
            && let Some(count) = unblocks_now.get_mut(active_blockers[0])
        {
            *count += 1;
        }
        for u_at in active_blockers {
            if let Some(row) = waiters.get_mut(u_at) {
                row.push(v_at);
            }
        }
    }
    for row in &mut waiters {
        row.sort_unstable();
        row.dedup();
    }
    GraphBuild {
        active,
        active_by_uid,
        waiters,
        unblocks_now,
    }
}

struct DagMetrics {
    effective_priority: Vec<IntegerField>,
    unblocks_transitive: Option<Vec<usize>>,
    downstream_depth: Vec<usize>,
}

struct Condensed {
    sccs: Vec<Vec<usize>>,
    assigned: Vec<usize>,
    edges: Vec<Vec<usize>>,
}

fn condense_sccs(count: usize, waiters: &[Vec<usize>]) -> Condensed {
    let nodes: Vec<usize> = (0..count).collect();
    let mut sccs = strongly_connected(&nodes, &|&at| waiters.get(at).cloned().unwrap_or_default());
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
    let mut edges: Vec<Vec<usize>> = vec![Vec::new(); sccs.len()];
    for (u, targets) in waiters.iter().enumerate() {
        let from = assigned[u];
        for &v in targets {
            let to = assigned[v];
            if from != to {
                edges[from].push(to);
            }
        }
    }
    for row in &mut edges {
        row.sort_unstable();
        row.dedup();
    }
    Condensed {
        sccs,
        assigned,
        edges,
    }
}

fn compute_dag_metrics(active: &[&Issue], waiters: &[Vec<usize>]) -> DagMetrics {
    let count = active.len();
    let Condensed {
        sccs,
        assigned,
        edges,
    } = condense_sccs(count, waiters);
    let scc_count = sccs.len();
    let order = topo_bottom_up(scc_count, &edges);
    let mut scc_prio: Vec<IntegerField> = sccs
        .iter()
        .map(|members| {
            members
                .iter()
                .map(|&n| active[n].priority())
                .min()
                .unwrap_or_else(|| IntegerField::from(2))
        })
        .collect();
    let mut scc_depth = vec![0usize; scc_count];
    let words = if count <= BITSET_NODE_CAP {
        count.div_ceil(64)
    } else {
        0
    };
    let mut bits: Vec<Vec<u64>> = vec![vec![0u64; words]; if words > 0 { scc_count } else { 0 }];
    for &scc in &order {
        if words > 0 {
            for &node in &sccs[scc] {
                bits[scc][node / 64] |= 1u64 << (node % 64);
            }
        }
        for &down in &edges[scc] {
            if scc_prio[down] < scc_prio[scc] {
                scc_prio[scc] = scc_prio[down].clone();
            }
            scc_depth[scc] = scc_depth[scc].max(scc_depth[down].saturating_add(1));
            if words > 0 {
                let down_bits = bits[down].clone();
                for (dst, src) in bits[scc].iter_mut().zip(down_bits) {
                    *dst |= src;
                }
            }
        }
    }
    let effective_priority = (0..count).map(|n| scc_prio[assigned[n]].clone()).collect();
    let downstream_depth = (0..count).map(|n| scc_depth[assigned[n]]).collect();
    let unblocks_transitive = (words > 0).then(|| {
        (0..count)
            .map(|n| {
                let reached: usize = bits[assigned[n]]
                    .iter()
                    .map(|w| w.count_ones() as usize)
                    .sum();
                reached.saturating_sub(1)
            })
            .collect()
    });
    DagMetrics {
        effective_priority,
        unblocks_transitive,
        downstream_depth,
    }
}

fn topo_bottom_up(count: usize, edges: &[Vec<usize>]) -> Vec<usize> {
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
            if let Some(&child) = edges[current].get(*next) {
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

fn compute_epic_remaining(
    state: &State,
    epics: &[EpicProgress],
    graph: &GraphBuild<'_>,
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

impl State {
    pub fn leverage(&self) -> Leverage<'_> {
        let readiness = self.readiness();
        let lists = self.blocker_lists();
        let graph = build_waiter_graph(self, &lists);
        let dag = compute_dag_metrics(&graph.active, &graph.waiters);
        let mut epics: Vec<EpicProgress> = graph
            .active
            .iter()
            .filter(|issue| issue.issue_type() == "epic")
            .filter_map(|issue| self.epic_progress_of(issue.uid(), &readiness))
            .collect();
        epics.sort_by(|a, b| a.priority.cmp(&b.priority).then_with(|| a.id.cmp(&b.id)));
        let epic_remaining = compute_epic_remaining(self, &epics, &graph);
        Leverage {
            readiness,
            active: graph.active,
            active_by_uid: graph.active_by_uid,
            waiters: graph.waiters,
            effective_priority: dag.effective_priority,
            unblocks_now: graph.unblocks_now,
            unblocks_transitive: dag.unblocks_transitive,
            downstream_depth: dag.downstream_depth,
            epic_remaining,
            epics,
        }
    }

    pub fn epic_progress_of(
        &self,
        uid: EventId,
        readiness: &Readiness<'_>,
    ) -> Option<EpicProgress> {
        let epic = self.issue(uid)?;
        let descendants = self.descendants(uid);
        let mut done = 0usize;
        let mut ready = 0usize;
        let mut held = 0usize;
        for child_uid in &descendants {
            let Some(child) = self.issue(*child_uid) else {
                continue;
            };
            if self.is_done(child) {
                done += 1;
            } else if child.claim().is_some() || !child.provisional_claims().is_empty() {
                held += 1;
            } else if self.is_ready(readiness, child) {
                ready += 1;
            }
        }
        Some(EpicProgress {
            id: epic.key().to_owned(),
            uid,
            title: epic.title().to_owned(),
            priority: epic.priority(),
            done,
            total: descendants.len(),
            ready,
            held,
        })
    }

    pub fn ancestor_epics(&self, uid: EventId) -> Vec<&Issue> {
        let Some(start) = self.issue(uid) else {
            return Vec::new();
        };
        let mut seen = HashSet::from([uid]);
        let mut stack = self.parents_of(start);
        let mut epics = Vec::new();
        while let Some(parent) = stack.pop() {
            if !seen.insert(parent.uid()) {
                continue;
            }
            if parent.issue_type() == "epic" {
                epics.push(parent);
            }
            stack.extend(self.parents_of(parent));
        }
        epics.sort_by(|a, b| a.key().cmp(b.key()));
        epics
    }

    pub fn ready_uids(&self) -> HashSet<EventId> {
        let readiness = self.readiness();
        self.issues()
            .filter(|issue| self.is_ready(&readiness, issue))
            .map(Issue::uid)
            .collect()
    }
}

#[cfg(test)]
mod tests;
