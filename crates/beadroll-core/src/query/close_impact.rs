use std::collections::{BTreeSet, HashMap, HashSet};

use crate::event::{Field, status};
use crate::id::EventId;
use crate::state::{Issue, State};

use super::{EpicProgress, Readiness};

#[derive(Clone, Debug, Default)]
pub struct BeforeClose {
    blocked_before: HashSet<EventId>,
    expand_seeds: HashMap<EventId, Vec<EventId>>,
    epic_seeds: HashMap<EventId, Vec<EventId>>,
    expand_edges: HashMap<EventId, Vec<EventId>>,
    open_epics: BTreeSet<EventId>,
}

impl BeforeClose {
    pub fn has_candidates(&self) -> bool {
        !self.blocked_before.is_empty() || !self.open_epics.is_empty()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CloseImpact {
    pub unblocked: Vec<EventId>,
    pub epic_progress: Vec<EpicProgress>,
}

impl State {
    pub fn before_close(&self, readiness: &Readiness<'_>, closing: &[EventId]) -> BeforeClose {
        if closing.is_empty() {
            return BeforeClose::default();
        }
        let open_epics: BTreeSet<EventId> = self
            .ancestor_epics_of(closing)
            .into_iter()
            .filter(|epic| !self.is_done(epic))
            .map(Issue::uid)
            .collect();
        let mut potential: HashSet<EventId> = HashSet::new();
        let mut queued: HashSet<EventId> = HashSet::new();
        let mut expand: Vec<EventId> = Vec::new();
        let mut expand_seeds: HashMap<EventId, Vec<EventId>> = HashMap::new();
        let mut epic_seeds: HashMap<EventId, Vec<EventId>> = HashMap::new();
        let mut expand_edges: HashMap<EventId, Vec<EventId>> = HashMap::new();
        for &uid in closing {
            for &dep in self.blocking_dependents(uid) {
                if dep != uid {
                    expand_seeds.entry(uid).or_default().push(dep);
                    enqueue(dep, &mut potential, &mut queued, &mut expand);
                }
            }
            if let Some(issue) = self.issue(uid) {
                if passes_blocker_to_children(self, readiness, issue) {
                    for &child in self.children(uid) {
                        if child != uid {
                            expand_seeds.entry(uid).or_default().push(child);
                            enqueue(child, &mut potential, &mut queued, &mut expand);
                        }
                    }
                }
                for parent in self.parents_of(issue) {
                    if parent.uid() != uid && parent.issue_type() == "epic" && !self.is_done(parent)
                    {
                        epic_seeds.entry(uid).or_default().push(parent.uid());
                        potential.insert(parent.uid());
                    }
                }
            }
        }
        while let Some(uid) = expand.pop() {
            if self.issue(uid).is_none_or(|issue| self.is_done(issue)) {
                continue;
            }
            for &child in self.children(uid) {
                if child != uid {
                    expand_edges.entry(uid).or_default().push(child);
                    enqueue(child, &mut potential, &mut queued, &mut expand);
                }
            }
        }
        let blocked_before: HashSet<EventId> = potential
            .into_iter()
            .filter(|&uid| {
                self.issue(uid).is_some_and(|issue| {
                    issue.status() == status::OPEN
                        && issue.claim().is_none()
                        && !self.disputed(issue, Field::Status)
                        && readiness.is_blocked(issue)
                })
            })
            .collect();
        if blocked_before.is_empty() {
            expand_seeds.clear();
            epic_seeds.clear();
            expand_edges.clear();
        }
        BeforeClose {
            blocked_before,
            expand_seeds,
            epic_seeds,
            expand_edges,
            open_epics,
        }
    }

    pub fn close_impact(
        &self,
        readiness: &Readiness<'_>,
        before: &BeforeClose,
        kept_closed: &[EventId],
    ) -> CloseImpact {
        let surviving: Vec<EventId> = kept_closed
            .iter()
            .copied()
            .filter(|uid| self.issue(*uid).is_some_and(|issue| self.is_done(issue)))
            .collect();
        if surviving.is_empty() {
            return CloseImpact::default();
        }
        let surviving_set: HashSet<EventId> = surviving.iter().copied().collect();
        let reachable = before.reach_from(&surviving);
        let mut newly_ready: Vec<&Issue> = reachable
            .into_iter()
            .filter(|uid| before.blocked_before.contains(uid) && !surviving_set.contains(uid))
            .filter_map(|uid| self.issue(uid))
            .filter(|issue| self.is_ready(readiness, issue))
            .collect();
        newly_ready.sort_by(|a, b| a.key().cmp(b.key()));
        let unblocked: Vec<EventId> = newly_ready.into_iter().map(Issue::uid).collect();
        let epic_uids: BTreeSet<EventId> = self
            .ancestor_epics_of(&surviving)
            .into_iter()
            .filter(|epic| !surviving_set.contains(&epic.uid()) && !self.is_done(epic))
            .map(Issue::uid)
            .collect();
        let mut epic_progress = if epic_uids.is_empty() {
            Vec::new()
        } else {
            self.epic_progress(readiness, Some(&epic_uids))
        };
        epic_progress.sort_by(|a, b| a.id.cmp(&b.id));
        CloseImpact {
            unblocked,
            epic_progress,
        }
    }
}

impl BeforeClose {
    fn reach_from(&self, closed: &[EventId]) -> HashSet<EventId> {
        let mut reached = HashSet::new();
        let mut expanded = HashSet::new();
        let mut stack = Vec::new();
        for &uid in closed {
            if let Some(epics) = self.epic_seeds.get(&uid) {
                reached.extend(epics.iter().copied());
            }
            if let Some(seeds) = self.expand_seeds.get(&uid) {
                for &seed in seeds {
                    reached.insert(seed);
                    if expanded.insert(seed) {
                        stack.push(seed);
                    }
                }
            }
        }
        while let Some(cur) = stack.pop() {
            if let Some(children) = self.expand_edges.get(&cur) {
                for &child in children {
                    reached.insert(child);
                    if expanded.insert(child) {
                        stack.push(child);
                    }
                }
            }
        }
        reached
    }
}

fn passes_blocker_to_children(st: &State, readiness: &Readiness<'_>, issue: &Issue) -> bool {
    if issue.issue_type() != "epic" {
        return readiness.is_blocked(issue);
    }
    let mut seen = HashSet::from([issue.uid()]);
    let mut stack = vec![issue];
    while let Some(cur) = stack.pop() {
        if !st.direct_blockers(cur).is_empty() {
            return true;
        }
        for parent in st.parents_of(cur) {
            if !st.is_done(parent) && seen.insert(parent.uid()) {
                stack.push(parent);
            }
        }
    }
    false
}

fn enqueue(
    uid: EventId,
    potential: &mut HashSet<EventId>,
    queued: &mut HashSet<EventId>,
    expand: &mut Vec<EventId>,
) {
    potential.insert(uid);
    if queued.insert(uid) {
        expand.push(uid);
    }
}

#[cfg(test)]
mod tests;
