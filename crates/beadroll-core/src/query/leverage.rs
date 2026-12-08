mod epics;
mod graph;

use std::cmp::Reverse;
use std::collections::{BTreeSet, HashMap, HashSet};

use crate::event::Field;
use crate::id::EventId;
use crate::json::{Fields, Value};
use crate::op::IntegerField;
use crate::state::{Issue, State};
use crate::time::parse_timestamp_nanos;

use super::Readiness;
use epics::{compute_epic_remaining, compute_epics, compute_epics_for};
use graph::{CondensedReach, build_relay_graph, compute_dag_metrics};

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
    pub blocked: bool,
    pub closed: bool,
}

impl EpicProgress {
    pub fn remaining(&self) -> usize {
        self.total.saturating_sub(self.done)
    }

    pub fn ready_to_close(&self) -> bool {
        !self.closed && self.total > 0 && self.done == self.total && !self.blocked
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
    edges: Vec<Vec<usize>>,
    effective_priority: Vec<IntegerField>,
    unblocks_now: Vec<usize>,
    unblocks_transitive: Option<Vec<usize>>,
    fallback: Option<Box<CondensedReach>>,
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
        let unblocks_transitive = match (&self.unblocks_transitive, &self.fallback) {
            (Some(counts), _) => counts.get(at).copied().unwrap_or(0),
            (None, Some(reach)) => reach.of_node(at),
            (None, None) => 0,
        };
        self.leverage_at(issue, at, unblocks_transitive)
    }

    fn leverage_at(&self, issue: &Issue, at: usize, unblocks_transitive: usize) -> IssueLeverage {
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

    pub fn effective_priority(&self, issue: &Issue) -> IntegerField {
        self.active_by_uid
            .get(&issue.uid())
            .and_then(|&at| self.effective_priority.get(at))
            .cloned()
            .unwrap_or_else(|| issue.priority())
    }

    pub fn metrics_for(&self, items: &[&Issue]) -> HashMap<EventId, IssueLeverage> {
        let batched = self.fallback.as_ref().map(|reach| {
            let nodes: Vec<usize> = items
                .iter()
                .filter_map(|issue| self.active_by_uid.get(&issue.uid()).copied())
                .collect();
            reach.counts_for_nodes(&nodes)
        });
        items
            .iter()
            .map(|issue| {
                let info = match self.active_by_uid.get(&issue.uid()).copied() {
                    None => IssueLeverage {
                        effective_priority: issue.priority(),
                        unblocks_now: 0,
                        unblocks_transitive: 0,
                        downstream_depth: 0,
                        epic_remaining: None,
                    },
                    Some(at) => {
                        let trans = match (&self.unblocks_transitive, &batched) {
                            (Some(counts), _) => counts.get(at).copied().unwrap_or(0),
                            (None, Some(counts)) => counts.get(&at).copied().unwrap_or(0),
                            (None, None) => 0,
                        };
                        self.leverage_at(issue, at, trans)
                    }
                };
                (issue.uid(), info)
            })
            .collect()
    }

    pub fn readiness(&self) -> &Readiness<'a> {
        &self.readiness
    }

    pub fn epics(&self) -> &[EpicProgress] {
        &self.epics
    }

    pub fn sort(&self, items: &mut [&Issue], order: SortOrder) {
        let _ = self.sort_with_metrics(items, order);
    }

    pub fn sort_with_metrics(
        &self,
        items: &mut [&Issue],
        order: SortOrder,
    ) -> HashMap<EventId, IssueLeverage> {
        match order {
            SortOrder::Priority => {
                super::sort_for_listing(items);
                HashMap::new()
            }
            SortOrder::Recent => {
                sort_recent(items);
                HashMap::new()
            }
            SortOrder::Leverage => {
                let metrics = self.metrics_for(items);
                items.sort_by(|a, b| compare_leverage(a, b, &metrics));
                metrics
            }
            SortOrder::EpicFinish => {
                let metrics = self.metrics_for(items);
                items.sort_by(|a, b| {
                    let la = metrics.get(&a.uid());
                    let lb = metrics.get(&b.uid());
                    let rem_a = la.and_then(|l| l.epic_remaining).unwrap_or(usize::MAX);
                    let rem_b = lb.and_then(|l| l.epic_remaining).unwrap_or(usize::MAX);
                    rem_a
                        .cmp(&rem_b)
                        .then_with(|| compare_leverage(a, b, &metrics))
                });
                metrics
            }
        }
    }

    pub fn bottlenecks(&self, scope: Option<&BTreeSet<EventId>>) -> Vec<Bottleneck<'a>> {
        let real_count = self.active.len();
        let mut out: Vec<(usize, Bottleneck<'a>)> = Vec::new();
        for (root_at, &blocker) in self.active.iter().enumerate() {
            if self.readiness.is_blocked(blocker) || self.edges[root_at].is_empty() {
                continue;
            }
            let mut seen = HashSet::from([root_at]);
            let mut stack = self.edges[root_at].clone();
            let mut blocked: Vec<&'a Issue> = Vec::new();
            while let Some(node) = stack.pop() {
                if !seen.insert(node) {
                    continue;
                }
                if node < real_count {
                    let issue = self.active[node];
                    if !self.readiness.is_blocked(issue) {
                        continue;
                    }
                    if scope.is_none_or(|allowed| allowed.contains(&issue.uid())) {
                        blocked.push(issue);
                    }
                }
                stack.extend(self.edges[node].iter().copied());
            }
            if !blocked.is_empty() {
                blocked.sort_by(|a, b| a.key().cmp(b.key()));
                out.push((root_at, Bottleneck { blocker, blocked }));
            }
        }
        out.sort_by(|(ia, a), (ib, b)| {
            (Reverse(a.blocked.len()).cmp(&Reverse(b.blocked.len())))
                .then_with(|| self.effective_priority[*ia].cmp(&self.effective_priority[*ib]))
                .then_with(|| a.blocker.key().cmp(b.blocker.key()))
        });
        out.into_iter().map(|(_, b)| b).collect()
    }
}

pub fn sort_recent(items: &mut [&Issue]) {
    let mut keyed: Vec<(Option<i128>, &Issue)> = items
        .iter()
        .map(|&issue| (parse_timestamp_nanos(issue.updated_at()), issue))
        .collect();
    keyed.sort_by(|(ta, a), (tb, b)| {
        Reverse(*ta)
            .cmp(&Reverse(*tb))
            .then_with(|| Reverse(a.updated_at()).cmp(&Reverse(b.updated_at())))
            .then_with(|| a.priority().cmp(&b.priority()))
            .then_with(|| a.key().cmp(b.key()))
    });
    for (slot, (_, issue)) in items.iter_mut().zip(keyed) {
        *slot = issue;
    }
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

impl State {
    pub fn leverage(&self) -> Leverage<'_> {
        let readiness = self.readiness();
        let graph = build_relay_graph(self);
        let dag = compute_dag_metrics(&graph.active, &graph.edges);
        let epics = compute_epics(self, &graph.active, &readiness, None);
        let epic_remaining = compute_epic_remaining(self, &epics, &graph);
        Leverage {
            readiness,
            active: graph.active,
            active_by_uid: graph.active_by_uid,
            edges: graph.edges,
            effective_priority: dag.effective_priority,
            unblocks_now: graph.unblocks_now,
            unblocks_transitive: dag.unblocks_transitive,
            fallback: dag.fallback,
            downstream_depth: dag.downstream_depth,
            epic_remaining,
            epics,
        }
    }

    pub fn epic_progress(
        &self,
        readiness: &Readiness<'_>,
        scope: Option<&BTreeSet<EventId>>,
    ) -> Vec<EpicProgress> {
        let active: Vec<&Issue> = self.issues().filter(|i| !self.is_done(i)).collect();
        compute_epics(self, &active, readiness, scope)
    }

    pub fn epic_progress_for(
        &self,
        uids: &[EventId],
        readiness: &Readiness<'_>,
    ) -> Vec<EpicProgress> {
        let targets: Vec<&Issue> = uids.iter().filter_map(|uid| self.issue(*uid)).collect();
        compute_epics_for(self, &targets, readiness)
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
            blocked: readiness.is_blocked(epic),
            closed: self.is_done(epic),
        })
    }

    pub fn ancestor_epics(&self, uid: EventId) -> Vec<&Issue> {
        self.ancestor_epics_of(&[uid])
    }

    pub fn ancestor_epics_of(&self, uids: &[EventId]) -> Vec<&Issue> {
        let mut seen: HashSet<EventId> = uids.iter().copied().collect();
        let mut stack: Vec<&Issue> = uids
            .iter()
            .filter_map(|uid| self.issue(*uid))
            .flat_map(|issue| self.parents_of(issue))
            .collect();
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
