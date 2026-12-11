use std::collections::{BTreeSet, HashMap, HashSet};

use crate::event::{Field, status};
use crate::id::EventId;
use crate::query::blocking;
use crate::state::{Issue, State};

use super::{EpicProgress, Readiness};

const POINT_QUERY_LIMIT: usize = 32;

#[derive(Clone, Debug, Default)]
pub struct BeforeClose {
    closing: HashSet<EventId>,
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

    pub fn has_closing(&self) -> bool {
        !self.closing.is_empty()
    }

    pub fn closes(&self, uid: EventId) -> bool {
        self.closing.contains(&uid)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CloseImpact {
    pub unblocked: Vec<EventId>,
    pub epic_progress: Vec<EpicProgress>,
}

impl State {
    pub fn before_close(&self, closing: &[EventId]) -> BeforeClose {
        let mut closing_set: HashSet<EventId> = HashSet::new();
        let closing: Vec<EventId> = closing
            .iter()
            .copied()
            .filter(|&uid| {
                self.issue(uid).is_some_and(|issue| !self.is_done(issue)) && closing_set.insert(uid)
            })
            .collect();
        if closing.is_empty() {
            return BeforeClose::default();
        }
        let open_epics: BTreeSet<EventId> = self
            .ancestor_epics_of(&closing)
            .into_iter()
            .filter(|epic| !self.is_done(epic))
            .map(Issue::uid)
            .collect();
        let rev_blocking = blocking_dependents_of(self, &closing_set);
        let mut potential: HashSet<EventId> = HashSet::new();
        let mut queued: HashSet<EventId> = HashSet::new();
        let mut expand: Vec<EventId> = Vec::new();
        let mut expand_seeds: HashMap<EventId, Vec<EventId>> = HashMap::new();
        let mut epic_seeds: HashMap<EventId, Vec<EventId>> = HashMap::new();
        let mut expand_edges: HashMap<EventId, Vec<EventId>> = HashMap::new();
        let mut with_children: Vec<&Issue> = Vec::new();
        for &uid in &closing {
            for &dep in rev_blocking.get(&uid).map_or(&[][..], Vec::as_slice) {
                if dep != uid {
                    expand_seeds.entry(uid).or_default().push(dep);
                    enqueue(dep, &mut potential, &mut queued, &mut expand);
                }
            }
            if let Some(issue) = self.issue(uid) {
                if self.children(uid).iter().any(|&child| child != uid) {
                    with_children.push(issue);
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
        let mut readiness: Option<Readiness<'_>> =
            (with_children.len() > POINT_QUERY_LIMIT).then(|| self.readiness());
        for issue in with_children {
            if passes_blocker_to_children(self, readiness.as_ref(), issue) {
                for &child in self.children(issue.uid()) {
                    if child != issue.uid() {
                        expand_seeds.entry(issue.uid()).or_default().push(child);
                        enqueue(child, &mut potential, &mut queued, &mut expand);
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
        if potential.is_empty() && open_epics.is_empty() {
            return BeforeClose {
                closing: closing_set,
                ..BeforeClose::default()
            };
        }
        let blocked_before = blocked_candidates(self, potential, &mut readiness);
        if blocked_before.is_empty() {
            expand_seeds.clear();
            epic_seeds.clear();
            expand_edges.clear();
        }
        BeforeClose {
            closing: closing_set,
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
        let mut surviving_set: HashSet<EventId> = HashSet::new();
        let surviving: Vec<EventId> = kept_closed
            .iter()
            .copied()
            .filter(|&uid| {
                before.closing.contains(&uid)
                    && self.issue(uid).is_some_and(|issue| self.is_done(issue))
                    && surviving_set.insert(uid)
            })
            .collect();
        if surviving.is_empty() {
            return CloseImpact::default();
        }
        let pre_reach = before.reach_from(&surviving);
        let post_reach = if pre_reach.is_empty() {
            HashSet::new()
        } else {
            post_reach_from(self, &surviving, &surviving_set)
        };
        let mut newly_ready: Vec<&Issue> = pre_reach
            .into_iter()
            .filter(|uid| {
                before.blocked_before.contains(uid)
                    && !surviving_set.contains(uid)
                    && post_reach.contains(uid)
            })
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

fn blocked_candidates<'a>(
    st: &'a State,
    potential: HashSet<EventId>,
    readiness: &mut Option<Readiness<'a>>,
) -> HashSet<EventId> {
    let eligible: Vec<&Issue> = potential
        .into_iter()
        .filter_map(|uid| st.issue(uid))
        .filter(|issue| {
            issue.status() == status::OPEN
                && issue.claim().is_none()
                && !st.disputed(issue, Field::Status)
        })
        .collect();
    if readiness.is_none() && eligible.len() > POINT_QUERY_LIMIT {
        *readiness = Some(st.readiness());
    }
    eligible
        .into_iter()
        .filter(|issue| match readiness {
            Some(held) => held.is_blocked(issue),
            None => st.is_blocked(issue),
        })
        .map(Issue::uid)
        .collect()
}

fn blocking_dependents_of(
    st: &State,
    targets: &HashSet<EventId>,
) -> HashMap<EventId, Vec<EventId>> {
    let mut deps: HashMap<EventId, Vec<EventId>> = HashMap::new();
    for issue in st.issues() {
        for edge in issue.deps().keys() {
            if blocking(edge.kind())
                && let Some(to) = edge.to().id()
                && targets.contains(&to)
            {
                deps.entry(to).or_default().push(issue.uid());
            }
        }
    }
    deps
}

fn post_reach_from(
    st: &State,
    surviving: &[EventId],
    surviving_set: &HashSet<EventId>,
) -> HashSet<EventId> {
    let rev_blocking = blocking_dependents_of(st, surviving_set);
    let post_passes = (surviving.len() > POINT_QUERY_LIMIT)
        .then(|| post_passes_blocker_to_children(st, surviving_set));
    let mut reached = HashSet::new();
    let mut expanded = HashSet::new();
    let mut stack = Vec::new();
    for &uid in surviving {
        for &dep in rev_blocking.get(&uid).map_or(&[][..], Vec::as_slice) {
            if dep != uid {
                enqueue(dep, &mut reached, &mut expanded, &mut stack);
            }
        }
        if let Some(issue) = st.issue(uid) {
            let passed = match &post_passes {
                Some(set) => set.contains(&uid),
                None => still_had_blocker(st, issue, surviving_set),
            };
            if passed {
                for &child in st.children(uid) {
                    if child != uid {
                        enqueue(child, &mut reached, &mut expanded, &mut stack);
                    }
                }
            }
            for parent in st.parents_of(issue) {
                if parent.uid() != uid && parent.issue_type() == "epic" && !st.is_done(parent) {
                    reached.insert(parent.uid());
                }
            }
        }
    }
    while let Some(cur) = stack.pop() {
        if st.issue(cur).is_none_or(|issue| st.is_done(issue)) {
            continue;
        }
        for &child in st.children(cur) {
            if child != cur {
                enqueue(child, &mut reached, &mut expanded, &mut stack);
            }
        }
    }
    reached
}

fn still_had_blocker(st: &State, root: &Issue, surviving: &HashSet<EventId>) -> bool {
    let mut seen = HashSet::from([root.uid()]);
    let mut stack = vec![root];
    while let Some(cur) = stack.pop() {
        let directly_blocked = cur.deps().keys().filter(|e| blocking(e.kind())).any(|e| {
            st.target(e.to())
                .is_some_and(|t| !st.is_done(t) || surviving.contains(&t.uid()))
        });
        if directly_blocked {
            return true;
        }
        for parent in st.parents_of(cur) {
            if (!st.is_done(parent) || surviving.contains(&parent.uid()))
                && seen.insert(parent.uid())
            {
                stack.push(parent);
            }
        }
    }
    false
}

fn post_passes_blocker_to_children(st: &State, surviving: &HashSet<EventId>) -> HashSet<EventId> {
    let is_active = |issue: &Issue| !st.is_done(issue) || surviving.contains(&issue.uid());
    let mut reached = HashSet::new();
    let mut stack = Vec::new();
    for issue in st.issues() {
        if !is_active(issue) {
            continue;
        }
        let directly_blocked = issue.deps().keys().filter(|e| blocking(e.kind())).any(|e| {
            st.target(e.to())
                .is_some_and(|t| !st.is_done(t) || surviving.contains(&t.uid()))
        });
        if directly_blocked && reached.insert(issue.uid()) {
            stack.push(issue.uid());
        }
    }
    while let Some(uid) = stack.pop() {
        for &child in st.children(uid) {
            if st.issue(child).is_some_and(is_active) && reached.insert(child) {
                stack.push(child);
            }
        }
    }
    reached
}

fn passes_blocker_to_children(
    st: &State,
    readiness: Option<&Readiness<'_>>,
    issue: &Issue,
) -> bool {
    if let Some(held) = readiness {
        return held.passes_blocker_to_children(issue);
    }
    if issue.issue_type() != "epic" {
        return st.is_blocked(issue);
    }
    let mut seen = HashSet::from([issue.uid()]);
    let mut stack = vec![issue];
    while let Some(cur) = stack.pop() {
        if st.holds_directly(cur) {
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
