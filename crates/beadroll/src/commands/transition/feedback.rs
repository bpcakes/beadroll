use std::collections::{BTreeSet, HashMap, HashSet};

use beadroll_core::event::{Field, status};
use beadroll_core::id::EventId;
use beadroll_core::query::{EpicProgress, Readiness, SortOrder, blocking};
use beadroll_core::state::{Issue, State};
use beadroll_core::text::str_of;
use beadroll_core::view::Brief;
use beadroll_store::view_outline;

use super::{CloseCandidates, WrittenTransition};
use crate::commands::{Context, Failure, Line};

const UNBLOCKED_NAMED: usize = 5;
const POINT_QUERY_CAP: usize = 64;

#[derive(Default)]
pub(super) struct CloseCauses {
    expand_seeds: HashMap<EventId, Vec<EventId>>,
    epic_seeds: HashMap<EventId, Vec<EventId>>,
    expand_edges: HashMap<EventId, Vec<EventId>>,
}

impl CloseCauses {
    fn surviving_causes(&self, closed_positions: &[(usize, EventId)]) -> HashMap<EventId, usize> {
        let mut latest: HashMap<EventId, usize> = HashMap::new();
        let mut expanded: HashSet<EventId> = HashSet::new();
        for &(pos, uid) in closed_positions.iter().rev() {
            if let Some(epics) = self.epic_seeds.get(&uid) {
                for &epic in epics {
                    latest.entry(epic).or_insert(pos);
                }
            }
            if let Some(seeds) = self.expand_seeds.get(&uid) {
                let mut stack: Vec<EventId> = Vec::new();
                for &seed in seeds {
                    latest.entry(seed).or_insert(pos);
                    if expanded.insert(seed) {
                        stack.push(seed);
                    }
                }
                while let Some(cur) = stack.pop() {
                    if let Some(children) = self.expand_edges.get(&cur) {
                        for &child in children {
                            latest.entry(child).or_insert(pos);
                            if expanded.insert(child) {
                                stack.push(child);
                            }
                        }
                    }
                }
            }
        }
        latest
    }
}

pub(super) struct PreparedClose {
    before_unready: Vec<EventId>,
    causes: CloseCauses,
    epics: BTreeSet<EventId>,
}

pub(super) fn has_close_candidates(written: &WrittenTransition) -> bool {
    written
        .close_candidates
        .as_ref()
        .is_some_and(CloseCandidates::has_any)
}

pub(super) fn prepare_close_candidates(st: &State, closing: &[EventId]) -> Option<PreparedClose> {
    if closing.is_empty() {
        return None;
    }
    let closing_set: HashSet<EventId> = closing.iter().copied().collect();
    let epics: BTreeSet<EventId> = st
        .ancestor_epics_of(closing)
        .into_iter()
        .filter(|epic| !closing_set.contains(&epic.uid()) && !st.is_done(epic))
        .map(Issue::uid)
        .collect();
    let mut potential: HashSet<EventId> = HashSet::new();
    let mut queued: HashSet<EventId> = HashSet::new();
    let mut expand: Vec<EventId> = Vec::new();
    let mut causes = CloseCauses::default();
    let mut surviving_parents: Vec<&Issue> = Vec::new();
    for &uid in closing {
        for &dep in st.blocking_dependents(uid) {
            if !closing_set.contains(&dep) {
                causes.expand_seeds.entry(uid).or_default().push(dep);
                enqueue(dep, &mut potential, &mut queued, &mut expand);
            }
        }
        if st
            .children(uid)
            .iter()
            .any(|child| !closing_set.contains(child))
            && let Some(issue) = st.issue(uid)
        {
            surviving_parents.push(issue);
        }
        if let Some(issue) = st.issue(uid) {
            for parent in st.parents_of(issue) {
                if parent.issue_type() == "epic"
                    && !closing_set.contains(&parent.uid())
                    && !st.is_done(parent)
                {
                    causes.epic_seeds.entry(uid).or_default().push(parent.uid());
                    potential.insert(parent.uid());
                }
            }
        }
    }
    let readiness = (surviving_parents.len() > POINT_QUERY_CAP).then(|| st.readiness());
    for parent in surviving_parents {
        let blocked = match &readiness {
            Some(ready) => ready.is_blocked(parent),
            None => st.is_blocked(parent),
        };
        if blocked {
            for &child in st.children(parent.uid()) {
                if !closing_set.contains(&child) {
                    causes
                        .expand_seeds
                        .entry(parent.uid())
                        .or_default()
                        .push(child);
                    enqueue(child, &mut potential, &mut queued, &mut expand);
                }
            }
        }
    }
    while let Some(uid) = expand.pop() {
        let Some(issue) = st.issue(uid) else {
            continue;
        };
        if st.is_done(issue) {
            continue;
        }
        for &child in st.children(uid) {
            if !closing_set.contains(&child) {
                causes.expand_edges.entry(uid).or_default().push(child);
                enqueue(child, &mut potential, &mut queued, &mut expand);
            }
        }
    }
    if potential.is_empty() && epics.is_empty() {
        return None;
    }
    let before_unready = filter_ready_state(
        st,
        readiness.as_ref(),
        potential.into_iter(),
        BlockedWant::Blocked,
    );
    if before_unready.is_empty() && epics.is_empty() {
        return None;
    }
    Some(PreparedClose {
        causes: if before_unready.is_empty() {
            CloseCauses::default()
        } else {
            causes
        },
        before_unready,
        epics,
    })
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

pub(super) fn finish_close_candidates(
    after_st: &State,
    prepared: PreparedClose,
    closed: Vec<EventId>,
) -> CloseCandidates {
    let closed_set: HashSet<EventId> = closed.iter().copied().collect();
    let remaining = prepared
        .before_unready
        .into_iter()
        .filter(|uid| !closed_set.contains(uid));
    let unblocked = filter_ready_state(after_st, None, remaining, BlockedWant::Unblocked);
    let epics: BTreeSet<EventId> = if prepared.epics.is_empty() {
        BTreeSet::new()
    } else {
        after_st
            .ancestor_epics_of(&closed)
            .into_iter()
            .filter(|epic| !closed_set.contains(&epic.uid()) && !after_st.is_done(epic))
            .map(Issue::uid)
            .collect()
    };
    let causes = if unblocked.is_empty() {
        CloseCauses::default()
    } else {
        prepared.causes
    };
    CloseCandidates {
        closed,
        unblocked,
        causes,
        epics,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BlockedWant {
    Blocked,
    Unblocked,
}

fn filter_ready_state(
    st: &State,
    cached: Option<&Readiness<'_>>,
    uids: impl Iterator<Item = EventId>,
    want: BlockedWant,
) -> Vec<EventId> {
    let eligible: Vec<&Issue> = uids
        .filter_map(|uid| st.issue(uid))
        .filter(|issue| {
            issue.status() == status::OPEN
                && issue.claim().is_none()
                && !st.disputed(issue, Field::Status)
        })
        .collect();
    if eligible.is_empty() {
        return Vec::new();
    }
    let want_blocked = want == BlockedWant::Blocked;
    if let Some(readiness) = cached {
        eligible
            .into_iter()
            .filter(|issue| readiness.is_blocked(issue) == want_blocked)
            .map(Issue::uid)
            .collect()
    } else if eligible.len() <= POINT_QUERY_CAP {
        eligible
            .into_iter()
            .filter(|issue| st.is_blocked(issue) == want_blocked)
            .map(Issue::uid)
            .collect()
    } else {
        let readiness = st.readiness();
        eligible
            .into_iter()
            .filter(|issue| readiness.is_blocked(issue) == want_blocked)
            .map(Issue::uid)
            .collect()
    }
}

pub(super) fn finalize_close_feedback(
    ctx: &Context<'_>,
    written: &mut WrittenTransition,
    cached_state: Option<&State>,
    lost: &[EventId],
) -> Result<(), Failure> {
    if !has_close_candidates(written) {
        return Ok(());
    }
    match cached_state {
        Some(st) => apply_close_feedback(st, written, lost),
        None => {
            let st = view_outline(ctx.ws)?;
            apply_close_feedback(&st, written, lost);
        }
    }
    Ok(())
}

pub(super) fn apply_close_feedback(st: &State, written: &mut WrittenTransition, lost: &[EventId]) {
    let Some(candidates) = &written.close_candidates else {
        return;
    };
    let kept_closed: Vec<EventId> = candidates
        .closed
        .iter()
        .copied()
        .filter(|uid| !lost.contains(uid) && st.issue(*uid).is_some_and(|issue| st.is_done(issue)))
        .collect();
    if kept_closed.is_empty() {
        return;
    }
    let kept_set: HashSet<EventId> = kept_closed.iter().copied().collect();
    let closed_positions: Vec<(usize, EventId)> = written
        .plan
        .issues
        .iter()
        .copied()
        .zip(&written.unchanged)
        .enumerate()
        .filter_map(|(pos, (uid, &was_unchanged))| {
            (!was_unchanged && kept_set.contains(&uid)).then_some((pos, uid))
        })
        .collect();
    if closed_positions.is_empty() {
        return;
    }
    let surviving_causes = if candidates.unblocked.is_empty() {
        HashMap::new()
    } else {
        candidates.causes.surviving_causes(&closed_positions)
    };
    let readiness = st.readiness();
    let mut lookup = CauseLookup::new(st, &kept_set, &closed_positions);
    let mut target_by_uid: HashMap<EventId, usize> = HashMap::new();
    let mut newly_ready: Vec<&Issue> = Vec::new();
    for uid in &candidates.unblocked {
        if !surviving_causes.contains_key(uid) {
            continue;
        }
        let Some(issue) = st.issue(*uid) else {
            continue;
        };
        if kept_set.contains(&issue.uid()) || !st.is_ready(&readiness, issue) {
            continue;
        }
        let Some(target) = lookup.latest_cause(issue) else {
            continue;
        };
        target_by_uid.insert(issue.uid(), target);
        newly_ready.push(issue);
    }
    if newly_ready.len() > 1 {
        st.leverage().sort(&mut newly_ready, SortOrder::Leverage);
    }
    let unblocked: Vec<Brief> = newly_ready.iter().map(|i| st.brief(i)).collect();
    let epic_uids: BTreeSet<EventId> = st
        .ancestor_epics_of(&kept_closed)
        .into_iter()
        .filter(|epic| !kept_set.contains(&epic.uid()) && !st.is_done(epic))
        .map(Issue::uid)
        .collect();
    let mut epics: Vec<EpicProgress> = if epic_uids.len() <= 1 {
        epic_uids
            .into_iter()
            .filter_map(|uid| st.epic_progress_of(uid, &readiness))
            .collect()
    } else {
        st.epic_progress(&readiness, Some(&epic_uids))
    };
    epics.sort_by(|a, b| a.id.cmp(&b.id));
    attach_close_feedback(
        st,
        written,
        &FeedbackAttach {
            closed_positions: &closed_positions,
            target_by_uid: &target_by_uid,
            newly_ready: &newly_ready,
            unblocked: &unblocked,
            epics: &epics,
        },
    );
    written.unblocked = unblocked;
    written.epic_progress = epics;
}

struct FeedbackAttach<'a> {
    closed_positions: &'a [(usize, EventId)],
    target_by_uid: &'a HashMap<EventId, usize>,
    newly_ready: &'a [&'a Issue],
    unblocked: &'a [Brief],
    epics: &'a [EpicProgress],
}

fn attach_close_feedback(st: &State, written: &mut WrittenTransition, attach: &FeedbackAttach<'_>) {
    let Some(&(fallback_pos, _)) = attach.closed_positions.last() else {
        return;
    };
    for (issue, brief) in attach.newly_ready.iter().zip(attach.unblocked) {
        let Some(&target) = attach.target_by_uid.get(&issue.uid()) else {
            continue;
        };
        if let Some(slot) = written.items.get_mut(target) {
            slot.unblocked.push(brief.clone());
        }
    }
    if attach.closed_positions.len() == 1 {
        if let Some(slot) = written.items.get_mut(fallback_pos) {
            slot.epic_progress = attach.epics.to_vec();
        }
        return;
    }
    let epic_owner = latest_closed_under_epics(st, attach.closed_positions);
    for epic in attach.epics {
        let target = epic_owner.get(&epic.uid).copied().unwrap_or(fallback_pos);
        if let Some(slot) = written.items.get_mut(target) {
            slot.epic_progress.push(epic.clone());
        }
    }
}

fn latest_closed_under_epics(
    st: &State,
    closed_positions: &[(usize, EventId)],
) -> HashMap<EventId, usize> {
    let mut owners = HashMap::new();
    let mut visited = HashSet::new();
    for &(pos, uid) in closed_positions.iter().rev() {
        let mut stack = vec![uid];
        while let Some(cur) = stack.pop() {
            let Some(issue) = st.issue(cur) else {
                continue;
            };
            for parent in st.parents_of(issue) {
                if visited.insert(parent.uid()) {
                    if parent.issue_type() == "epic" {
                        owners.insert(parent.uid(), pos);
                    }
                    stack.push(parent.uid());
                }
            }
        }
    }
    owners
}

struct CauseLookup<'a> {
    st: &'a State,
    closed: &'a HashSet<EventId>,
    pos_by_uid: HashMap<EventId, usize>,
    had_blocker: HashMap<EventId, bool>,
    open_cause: HashMap<EventId, Option<usize>>,
}

impl<'a> CauseLookup<'a> {
    fn new(
        st: &'a State,
        closed: &'a HashSet<EventId>,
        closed_positions: &[(usize, EventId)],
    ) -> Self {
        let pos_by_uid = closed_positions
            .iter()
            .map(|&(pos, uid)| (uid, pos))
            .collect();
        Self {
            st,
            closed,
            pos_by_uid,
            had_blocker: HashMap::new(),
            open_cause: HashMap::new(),
        }
    }

    fn latest_cause(&mut self, issue: &Issue) -> Option<usize> {
        let mut best = self.inherited_cause(issue.uid());
        if issue.issue_type() == "epic" {
            for &child in self.st.children(issue.uid()) {
                if let Some(&pos) = self.pos_by_uid.get(&child) {
                    best = best.max(Some(pos));
                }
            }
        }
        best
    }

    fn inherited_cause(&mut self, start: EventId) -> Option<usize> {
        if let Some(&cached) = self.open_cause.get(&start) {
            return cached;
        }
        let mut on_path: HashSet<EventId> = HashSet::new();
        let mut has_cycle = false;
        let mut order: Vec<EventId> = Vec::new();
        let mut discovered: HashSet<EventId> = HashSet::from([start]);
        let open_parents = |uid: EventId| -> Vec<EventId> {
            self.st
                .issue(uid)
                .map(|issue| {
                    self.st
                        .parents_of(issue)
                        .into_iter()
                        .filter(|p| !self.closed.contains(&p.uid()) && !self.st.is_done(p))
                        .map(Issue::uid)
                        .collect()
                })
                .unwrap_or_default()
        };
        let mut stack: Vec<(EventId, Vec<EventId>, usize)> = vec![(start, open_parents(start), 0)];
        on_path.insert(start);
        while let Some((uid, parents, next)) = stack.last_mut() {
            let cur = *uid;
            if let Some(&parent) = parents.get(*next) {
                *next += 1;
                if self.open_cause.contains_key(&parent) {
                    continue;
                }
                if on_path.contains(&parent) {
                    has_cycle = true;
                } else if discovered.insert(parent) {
                    on_path.insert(parent);
                    stack.push((parent, open_parents(parent), 0));
                }
            } else {
                on_path.remove(&cur);
                order.push(cur);
                stack.pop();
            }
        }
        if has_cycle {
            let mut best = None;
            for uid in discovered {
                best = best.max(self.direct_and_closed_parent_cause(uid));
                if let Some(issue) = self.st.issue(uid) {
                    for parent in self.st.parents_of(issue) {
                        if let Some(&cached) = self.open_cause.get(&parent.uid()) {
                            best = best.max(cached);
                        }
                    }
                }
            }
            self.open_cause.insert(start, best);
            return best;
        }
        for uid in order {
            let mut best = self.direct_and_closed_parent_cause(uid);
            if let Some(issue) = self.st.issue(uid) {
                for parent in self.st.parents_of(issue) {
                    if !self.closed.contains(&parent.uid())
                        && !self.st.is_done(parent)
                        && let Some(&cached) = self.open_cause.get(&parent.uid())
                    {
                        best = best.max(cached);
                    }
                }
            }
            self.open_cause.insert(uid, best);
        }
        self.open_cause.get(&start).copied().flatten()
    }

    fn direct_and_closed_parent_cause(&mut self, uid: EventId) -> Option<usize> {
        let issue = self.st.issue(uid)?;
        let mut best: Option<usize> = None;
        for edge in issue.deps().keys().filter(|e| blocking(e.kind())) {
            if let Some(target) = self.st.target(edge.to())
                && let Some(&pos) = self.pos_by_uid.get(&target.uid())
            {
                best = best.max(Some(pos));
            }
        }
        let closed_parents: Vec<EventId> = self
            .st
            .parents_of(issue)
            .into_iter()
            .filter(|p| self.closed.contains(&p.uid()))
            .map(Issue::uid)
            .collect();
        for parent_uid in closed_parents {
            if self.had_blocker_before_close(parent_uid)
                && let Some(&pos) = self.pos_by_uid.get(&parent_uid)
            {
                best = best.max(Some(pos));
            }
        }
        best
    }

    fn had_blocker_before_close(&mut self, root: EventId) -> bool {
        if let Some(&cached) = self.had_blocker.get(&root) {
            return cached;
        }
        let mut visited = HashSet::from([root]);
        let mut stack = vec![root];
        let mut found = false;
        while let Some(uid) = stack.pop() {
            if let Some(&cached) = self.had_blocker.get(&uid) {
                if cached {
                    found = true;
                    break;
                }
                continue;
            }
            let Some(cur) = self.st.issue(uid) else {
                continue;
            };
            if cur
                .deps()
                .keys()
                .filter(|e| blocking(e.kind()))
                .any(|edge| {
                    self.st
                        .target(edge.to())
                        .is_some_and(|t| !self.st.is_done(t) || self.closed.contains(&t.uid()))
                })
            {
                found = true;
                break;
            }
            for parent in self.st.parents_of(cur) {
                if (!self.st.is_done(parent) || self.closed.contains(&parent.uid()))
                    && visited.insert(parent.uid())
                {
                    stack.push(parent.uid());
                }
            }
        }
        self.had_blocker.insert(root, found);
        found
    }
}

pub(super) fn append_close_feedback(
    lines: &mut Vec<Line>,
    unblocked: &[Brief],
    epic_progress: &[EpicProgress],
) {
    if !unblocked.is_empty() {
        let mut names: Vec<String> = unblocked
            .iter()
            .take(UNBLOCKED_NAMED)
            .map(|b| format!("{} [P{}] {}", b.id, str_of(&b.priority), b.title_text()))
            .collect();
        let extra = unblocked.len().saturating_sub(UNBLOCKED_NAMED);
        if extra > 0 {
            names.push(format!("and {extra} more"));
        }
        lines.push(Line::from(format!(
            "Unblocked (now ready): {}",
            names.join(", ")
        )));
    }
    for epic in epic_progress.iter().filter(|e| e.ready_to_close()) {
        lines.push(Line::from(format!(
            "Epic {}: all {} children done — ready to close ({})",
            epic.id, epic.total, epic.title
        )));
    }
}
