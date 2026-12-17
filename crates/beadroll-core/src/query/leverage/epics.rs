use std::collections::{BTreeSet, HashMap, HashSet};

use crate::id::EventId;
use crate::state::{Issue, State};

use super::super::Readiness;
use super::super::dag::descendant_sums;
use super::EpicProgress;

#[derive(Clone, Copy, Default)]
struct SubtreeTally {
    done: usize,
    total: usize,
    ready: usize,
    held: usize,
}

impl SubtreeTally {
    fn is_zero(&self) -> bool {
        self.total == 0
    }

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

fn own_tally(
    state: &State,
    readiness: &Readiness<'_>,
    issue: &Issue,
    excluded: &HashSet<EventId>,
) -> SubtreeTally {
    let mut own = SubtreeTally {
        total: 1,
        ..SubtreeTally::default()
    };
    if state.is_done(issue) {
        own.done = 1;
    } else if issue.is_held() {
        own.held = 1;
    } else if state.is_ready(readiness, issue) && !excluded.contains(&issue.uid()) {
        own.ready = 1;
    }
    own
}

pub(super) fn compute_epics_for(
    state: &State,
    targets: &[&Issue],
    readiness: &Readiness<'_>,
) -> Vec<EpicProgress> {
    compute_epics_for_excluding(state, targets, readiness, &HashSet::new())
}

fn compute_epics_for_excluding(
    state: &State,
    targets: &[&Issue],
    readiness: &Readiness<'_>,
    excluded: &HashSet<EventId>,
) -> Vec<EpicProgress> {
    if targets.is_empty() {
        return Vec::new();
    }
    let uids: Vec<EventId> = targets.iter().map(|epic| epic.uid()).collect();
    let tallies = descendant_sums(
        state,
        &uids,
        |issue| own_tally(state, readiness, issue, excluded),
        SubtreeTally::is_zero,
        SubtreeTally::add_assign,
        SubtreeTally::sub_saturating,
    );
    targets
        .iter()
        .copied()
        .zip(tallies)
        .map(|(epic, t)| EpicProgress {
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
        .collect()
}

pub(super) fn compute_epics(
    state: &State,
    active: &[&Issue],
    readiness: &Readiness<'_>,
    scope: Option<&BTreeSet<EventId>>,
) -> Vec<EpicProgress> {
    compute_epics_excluding(state, active, readiness, scope, &HashSet::new())
}

pub(super) fn compute_epics_excluding(
    state: &State,
    active: &[&Issue],
    readiness: &Readiness<'_>,
    scope: Option<&BTreeSet<EventId>>,
    excluded: &HashSet<EventId>,
) -> Vec<EpicProgress> {
    let active_epics: Vec<&Issue> = active
        .iter()
        .copied()
        .filter(|issue| {
            issue.issue_type() == "epic"
                && scope.is_none_or(|allowed| allowed.contains(&issue.uid()))
        })
        .collect();
    let mut epics = compute_epics_for_excluding(state, &active_epics, readiness, excluded);
    epics.sort_by(|a, b| a.priority.cmp(&b.priority).then_with(|| a.id.cmp(&b.id)));
    epics
}

pub(super) fn compute_epic_remaining(
    state: &State,
    epics: &[EpicProgress],
    active_len: usize,
    active_by_uid: &HashMap<EventId, usize>,
) -> Vec<Option<usize>> {
    let mut out = vec![None; active_len];
    if epics.is_empty() {
        return out;
    }
    let mut ordered: Vec<(EventId, usize, bool)> = epics
        .iter()
        .map(|e| (e.uid, e.remaining(), e.ready_to_close()))
        .collect();
    ordered.sort_by_key(|&(_, rem, _)| rem);
    let mut done_visited: HashSet<EventId> = HashSet::new();
    for (epic_uid, rem, ready_to_close) in ordered {
        if ready_to_close
            && let Some(&at) = active_by_uid.get(&epic_uid)
            && out[at].is_none()
        {
            out[at] = Some(0);
        }
        let mut stack: Vec<EventId> = state.children(epic_uid).to_vec();
        while let Some(child_uid) = stack.pop() {
            if child_uid == epic_uid {
                continue;
            }
            if let Some(&at) = active_by_uid.get(&child_uid) {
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
