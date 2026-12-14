use std::collections::{BTreeSet, HashMap, HashSet};

use crate::event::{Field, status};
use crate::id::EventId;
use crate::query::blocking;
use crate::state::{Issue, State};

use super::{EpicProgress, Readiness};

const POINT_QUERY_LIMIT: usize = 32;

type Adjacency = HashMap<EventId, Vec<EventId>>;

#[derive(Clone, Debug, Default)]
pub struct BeforeClose {
    closing: HashSet<EventId>,
    blocked_before: HashSet<EventId>,
    expand_seeds: Adjacency,
    epic_seeds: Adjacency,
    expand_edges: Adjacency,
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
        let (closing, closing_set) = distinct_targets(closing, |uid| {
            self.issue(uid).is_some_and(|issue| !self.is_done(issue))
        });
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
        let mut reach = Reach::default();
        let mut expand_seeds = Adjacency::new();
        let mut epic_seeds = Adjacency::new();
        let mut expand_edges = Adjacency::new();
        let mut with_children: Vec<&Issue> = Vec::new();
        for &uid in &closing {
            if let Some(dependents) = rev_blocking.get(&uid) {
                reach.follow(uid, dependents, Some(&mut expand_seeds));
            }
            if let Some(issue) = self.issue(uid) {
                if self.children(uid).iter().any(|&child| child != uid) {
                    with_children.push(issue);
                }
                for epic in self.open_epic_parents(issue) {
                    epic_seeds.entry(uid).or_default().push(epic);
                    reach.found.insert(epic);
                }
            }
        }
        let mut readiness: Option<Readiness<'_>> =
            (with_children.len() > POINT_QUERY_LIMIT).then(|| self.readiness());
        for issue in with_children {
            if passes_blocker_to_children(self, readiness.as_ref(), issue) {
                let uid = issue.uid();
                reach.follow(uid, self.children(uid), Some(&mut expand_seeds));
            }
        }
        let potential = reach.through_children(self, Some(&mut expand_edges));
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
        let (surviving, surviving_set) = distinct_targets(kept_closed, |uid| {
            before.closing.contains(&uid)
                && self.issue(uid).is_some_and(|issue| self.is_done(issue))
        });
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
        newly_ready.sort_by_key(|issue| issue.key());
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

    fn open_epic_parents(&self, issue: &Issue) -> impl Iterator<Item = EventId> {
        self.parents_of(issue)
            .into_iter()
            .filter(move |parent| {
                parent.uid() != issue.uid()
                    && parent.issue_type() == "epic"
                    && !self.is_done(parent)
            })
            .map(Issue::uid)
    }
}

fn distinct_targets(
    targets: &[EventId],
    include: impl Fn(EventId) -> bool,
) -> (Vec<EventId>, HashSet<EventId>) {
    let mut seen = HashSet::new();
    let selected = targets
        .iter()
        .copied()
        .filter(|&uid| include(uid) && seen.insert(uid))
        .collect();
    (selected, seen)
}

impl BeforeClose {
    fn reach_from(&self, closed: &[EventId]) -> HashSet<EventId> {
        let mut reach = Reach::default();
        for &uid in closed {
            if let Some(epics) = self.epic_seeds.get(&uid) {
                reach.found.extend(epics.iter().copied());
            }
            if let Some(seeds) = self.expand_seeds.get(&uid) {
                reach.follow(uid, seeds, None);
            }
        }
        while let Some(uid) = reach.stack.pop() {
            if let Some(children) = self.expand_edges.get(&uid) {
                reach.follow(uid, children, None);
            }
        }
        reach.found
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

fn blocking_dependents_of(st: &State, targets: &HashSet<EventId>) -> Adjacency {
    let mut deps = Adjacency::new();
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
    let is_active = |issue: &Issue| !st.is_done(issue) || surviving_set.contains(&issue.uid());
    let post_passes = (surviving.len() > POINT_QUERY_LIMIT)
        .then(|| post_passes_blocker_to_children(st, is_active));
    let mut reach = Reach::default();
    for &uid in surviving {
        if let Some(dependents) = rev_blocking.get(&uid) {
            reach.follow(uid, dependents, None);
        }
        if let Some(issue) = st.issue(uid) {
            let passed = match &post_passes {
                Some(set) => set.contains(&uid),
                None => st.has_blocker(issue, is_active),
            };
            if passed {
                reach.follow(uid, st.children(uid), None);
            }
            reach.found.extend(st.open_epic_parents(issue));
        }
    }
    reach.through_children(st, None)
}

fn post_passes_blocker_to_children(
    st: &State,
    is_active: impl Fn(&Issue) -> bool,
) -> HashSet<EventId> {
    let mut reached = HashSet::new();
    let mut stack = Vec::new();
    for issue in st.issues() {
        if !is_active(issue) {
            continue;
        }
        if st.holds_directly(issue, &is_active) && reached.insert(issue.uid()) {
            stack.push(issue.uid());
        }
    }
    while let Some(uid) = stack.pop() {
        for &child in st.children(uid) {
            if st.issue(child).is_some_and(&is_active) && reached.insert(child) {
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
    st.has_blocker(issue, |target| !st.is_done(target))
}

#[derive(Default)]
struct Reach {
    // A parent epic counts even when no blocking path leads through it.
    found: HashSet<EventId>,
    queued: HashSet<EventId>,
    stack: Vec<EventId>,
}

impl Reach {
    fn follow(&mut self, from: EventId, targets: &[EventId], mut record: Option<&mut Adjacency>) {
        for &uid in targets {
            if uid == from {
                continue;
            }
            // Save each route so a later partial close can discard any of the others.
            if let Some(edges) = &mut record {
                edges.entry(from).or_default().push(uid);
            }
            self.found.insert(uid);
            if self.queued.insert(uid) {
                self.stack.push(uid);
            }
        }
    }

    fn through_children(
        mut self,
        st: &State,
        mut record: Option<&mut Adjacency>,
    ) -> HashSet<EventId> {
        while let Some(uid) = self.stack.pop() {
            if st.issue(uid).is_some_and(|issue| !st.is_done(issue)) {
                self.follow(uid, st.children(uid), record.as_deref_mut());
            }
        }
        self.found
    }
}

#[cfg(test)]
mod tests;
