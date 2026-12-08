mod epics;
mod graph;
mod types;

use std::cmp::Reverse;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::OnceLock;

use crate::event::Field;
use crate::id::EventId;
use crate::json::Value;
use crate::op::IntegerField;
use crate::state::{Issue, State};
use crate::time::parse_timestamp_nanos;

use super::Readiness;
use super::dag::CondensedDag;
use epics::{compute_epic_remaining, compute_epics, compute_epics_for};
use graph::{
    build_relay_edges, build_relay_graph, compute_dag_metrics, compute_effective_priority,
    find_bottlenecks,
};
pub use types::{Bottleneck, EpicProgress, IssueLeverage, SortOrder};

#[derive(Clone, Debug)]
enum ReadinessSlot<'a> {
    Owned(Readiness<'a>),
    Borrowed(&'a Readiness<'a>),
}

impl<'a> ReadinessSlot<'a> {
    fn as_ref(&self) -> &Readiness<'a> {
        match self {
            ReadinessSlot::Owned(r) => r,
            ReadinessSlot::Borrowed(r) => r,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum EpicMetricMode {
    Include,
    Skip,
}

#[derive(Clone, Debug)]
pub struct Leverage<'a> {
    state: &'a State,
    readiness: ReadinessSlot<'a>,
    active: Vec<&'a Issue>,
    active_by_uid: HashMap<EventId, usize>,
    edges: Vec<Vec<usize>>,
    dag: CondensedDag,
    scc_real_counts: Vec<usize>,
    effective_priority: Vec<IntegerField>,
    unblocks_now: Vec<usize>,
    downstream_depth: Vec<usize>,
    epics: OnceLock<Vec<EpicProgress>>,
    epic_remaining: OnceLock<Vec<Option<usize>>>,
}

impl<'a> Leverage<'a> {
    pub fn of(&self, issue: &Issue) -> IssueLeverage {
        let Some(&at) = self.active_by_uid.get(&issue.uid()) else {
            return inactive_leverage(issue);
        };
        let epic_remaining = self.epic_remaining_vec().get(at).copied().flatten();
        let trans = self
            .transitive_for_nodes(&[at])
            .into_iter()
            .next()
            .unwrap_or(0);
        self.leverage_at(issue, at, trans, epic_remaining)
    }

    pub fn of_with_epic_remaining(
        &self,
        issue: &Issue,
        epic_remaining: Option<usize>,
    ) -> IssueLeverage {
        let Some(&at) = self.active_by_uid.get(&issue.uid()) else {
            return inactive_leverage(issue);
        };
        let trans = self
            .transitive_for_nodes(&[at])
            .into_iter()
            .next()
            .unwrap_or(0);
        self.leverage_at(issue, at, trans, epic_remaining)
    }

    fn leverage_at(
        &self,
        issue: &Issue,
        at: usize,
        unblocks_transitive: usize,
        epic_remaining: Option<usize>,
    ) -> IssueLeverage {
        IssueLeverage {
            effective_priority: self
                .effective_priority
                .get(at)
                .cloned()
                .unwrap_or_else(|| issue.priority()),
            unblocks_now: self.unblocks_now.get(at).copied().unwrap_or(0),
            unblocks_transitive,
            downstream_depth: self.downstream_depth.get(at).copied().unwrap_or(0),
            epic_remaining,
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
        self.collect_metrics(items, EpicMetricMode::Include)
    }

    fn collect_metrics(
        &self,
        items: &[&Issue],
        epic_mode: EpicMetricMode,
    ) -> HashMap<EventId, IssueLeverage> {
        let nodes: Vec<usize> = items
            .iter()
            .filter_map(|issue| self.active_by_uid.get(&issue.uid()).copied())
            .collect();
        let transitive = self.transitive_for_nodes(&nodes);
        let trans_by_node: HashMap<usize, usize> = nodes.into_iter().zip(transitive).collect();
        let epic_rem = (epic_mode == EpicMetricMode::Include).then(|| self.epic_remaining_vec());
        items
            .iter()
            .map(|issue| {
                let info = match self.active_by_uid.get(&issue.uid()).copied() {
                    None => inactive_leverage(issue),
                    Some(at) => {
                        let trans = trans_by_node.get(&at).copied().unwrap_or(0);
                        let rem = epic_rem.and_then(|list| list.get(at).copied().flatten());
                        self.leverage_at(issue, at, trans, rem)
                    }
                };
                (issue.uid(), info)
            })
            .collect()
    }

    fn transitive_for_nodes(&self, nodes: &[usize]) -> Vec<usize> {
        let query_sccs: Vec<usize> = nodes
            .iter()
            .map(|&at| self.dag.assigned().get(at).copied().unwrap_or(usize::MAX))
            .collect();
        self.dag
            .reachable_counts(&query_sccs, &self.scc_real_counts)
            .into_iter()
            .map(|total| total.saturating_sub(1))
            .collect()
    }

    pub fn readiness(&self) -> &Readiness<'a> {
        self.readiness.as_ref()
    }

    pub fn epics(&self) -> &[EpicProgress] {
        self.epics
            .get_or_init(|| compute_epics(self.state, &self.active, self.readiness.as_ref(), None))
    }

    fn epic_remaining_vec(&self) -> &[Option<usize>] {
        self.epic_remaining.get_or_init(|| {
            compute_epic_remaining(
                self.state,
                self.epics(),
                self.active.len(),
                &self.active_by_uid,
            )
        })
    }

    pub fn sort(&self, items: &mut [&Issue], order: SortOrder) {
        match order {
            SortOrder::Priority => super::sort_for_listing(items),
            SortOrder::Recent => sort_recent(items),
            SortOrder::Leverage => {
                let metrics = self.collect_metrics(items, EpicMetricMode::Skip);
                items.sort_by(|a, b| compare_leverage(a, b, &metrics));
            }
            SortOrder::EpicFinish => {
                let _ = self.sort_with_metrics(items, SortOrder::EpicFinish);
            }
        }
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
        find_bottlenecks(
            &self.active,
            &self.edges,
            &self.effective_priority,
            self.readiness.as_ref(),
            scope,
        )
    }
}

fn inactive_leverage(issue: &Issue) -> IssueLeverage {
    IssueLeverage {
        effective_priority: issue.priority(),
        unblocks_now: 0,
        unblocks_transitive: 0,
        downstream_depth: 0,
        epic_remaining: None,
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
        self.build_leverage(ReadinessSlot::Owned(self.readiness()))
    }

    pub fn leverage_with<'a>(&'a self, readiness: &'a Readiness<'a>) -> Leverage<'a> {
        self.build_leverage(ReadinessSlot::Borrowed(readiness))
    }

    fn build_leverage<'a>(&'a self, readiness: ReadinessSlot<'a>) -> Leverage<'a> {
        let graph = build_relay_graph(self);
        let dag = compute_dag_metrics(&graph.active, &graph.edges);
        Leverage {
            state: self,
            readiness,
            active: graph.active,
            active_by_uid: graph.active_by_uid,
            edges: graph.edges,
            dag: dag.dag,
            scc_real_counts: dag.scc_real_counts,
            effective_priority: dag.effective_priority,
            unblocks_now: graph.unblocks_now,
            downstream_depth: dag.downstream_depth,
            epics: OnceLock::new(),
            epic_remaining: OnceLock::new(),
        }
    }

    pub fn bottlenecks(
        &self,
        readiness: &Readiness<'_>,
        scope: Option<&BTreeSet<EventId>>,
    ) -> Vec<Bottleneck<'_>> {
        let relay = build_relay_edges(self);
        let effective_priority = compute_effective_priority(&relay.active, &relay.edges);
        find_bottlenecks(
            &relay.active,
            &relay.edges,
            &effective_priority,
            readiness,
            scope,
        )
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
        compute_epics_for(self, &[epic], readiness)
            .into_iter()
            .next()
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
}

#[cfg(test)]
mod tests;
