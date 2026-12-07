use std::collections::{BTreeSet, HashMap, HashSet};

use beadroll_core::id::EventId;
use beadroll_core::query::{EpicProgress, SortOrder, blocking};
use beadroll_core::state::{Issue, State};
use beadroll_core::text::str_of;
use beadroll_core::view::Brief;
use beadroll_store::view_outline;

use super::{CloseCandidates, WrittenTransition};
use crate::commands::{Context, Failure, Line};

const UNBLOCKED_NAMED: usize = 5;

pub(super) fn has_close_candidates(written: &WrittenTransition) -> bool {
    written
        .close_candidates
        .as_ref()
        .is_some_and(CloseCandidates::has_any)
}

pub(super) fn collect_close_candidates(
    st: &State,
    before_ready: &HashSet<EventId>,
    closed: Vec<EventId>,
) -> CloseCandidates {
    let closed_set: HashSet<EventId> = closed.iter().copied().collect();
    let readiness = st.readiness();
    let unblocked: Vec<EventId> = st
        .issues()
        .filter(|issue| {
            !closed_set.contains(&issue.uid())
                && !before_ready.contains(&issue.uid())
                && st.is_ready(&readiness, issue)
        })
        .map(Issue::uid)
        .collect();
    let epics: BTreeSet<EventId> = st
        .ancestor_epics_of(&closed)
        .into_iter()
        .filter(|epic| !closed_set.contains(&epic.uid()) && !st.is_done(epic))
        .map(Issue::uid)
        .collect();
    CloseCandidates {
        closed,
        unblocked,
        epics,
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
        .filter(|uid| !lost.contains(uid))
        .collect();
    if kept_closed.is_empty() {
        return;
    }
    let kept_set: HashSet<EventId> = kept_closed.iter().copied().collect();
    let readiness = st.readiness();
    let mut newly_ready: Vec<&Issue> = candidates
        .unblocked
        .iter()
        .filter_map(|uid| st.issue(*uid))
        .filter(|issue| !kept_set.contains(&issue.uid()) && st.is_ready(&readiness, issue))
        .collect();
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
    attach_close_feedback(st, written, &kept_set, &newly_ready, &unblocked, &epics);
    written.unblocked = unblocked;
    written.epic_progress = epics;
}

fn attach_close_feedback(
    st: &State,
    written: &mut WrittenTransition,
    kept_set: &HashSet<EventId>,
    newly_ready: &[&Issue],
    unblocked: &[Brief],
    epics: &[EpicProgress],
) {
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
    let Some(&(fallback_pos, _)) = closed_positions.last() else {
        return;
    };
    if closed_positions.len() == 1 {
        if let Some(slot) = written.items.get_mut(fallback_pos) {
            slot.unblocked = unblocked.to_vec();
            slot.epic_progress = epics.to_vec();
        }
        return;
    }
    let pos_by_uid: HashMap<EventId, usize> = closed_positions
        .iter()
        .map(|&(pos, uid)| (uid, pos))
        .collect();
    for (issue, brief) in newly_ready.iter().zip(unblocked) {
        let causes = closed_causes_of(st, issue, kept_set);
        let target = causes
            .into_iter()
            .filter_map(|uid| pos_by_uid.get(&uid).copied())
            .max()
            .unwrap_or(fallback_pos);
        if let Some(slot) = written.items.get_mut(target) {
            slot.unblocked.push(brief.clone());
        }
    }
    let epic_owner = latest_closed_under_epics(st, &closed_positions);
    for epic in epics {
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

fn closed_causes_of(st: &State, issue: &Issue, closed: &HashSet<EventId>) -> HashSet<EventId> {
    let mut found = HashSet::new();
    let mut visited = HashSet::from([issue.uid()]);
    let mut stack = vec![issue];
    while let Some(cur) = stack.pop() {
        for edge in cur.deps().keys().filter(|e| blocking(e.kind())) {
            if let Some(target) = st.target(edge.to())
                && closed.contains(&target.uid())
            {
                found.insert(target.uid());
            }
        }
        for parent in st.parents_of(cur) {
            if closed.contains(&parent.uid()) {
                if had_blocker_before_close(st, parent, closed) {
                    found.insert(parent.uid());
                }
            } else if !st.is_done(parent) && visited.insert(parent.uid()) {
                stack.push(parent);
            }
        }
    }
    if issue.issue_type() == "epic" {
        for &child in st.children(issue.uid()) {
            if closed.contains(&child) {
                found.insert(child);
            }
        }
    }
    found
}

fn had_blocker_before_close(st: &State, root: &Issue, closed: &HashSet<EventId>) -> bool {
    let mut visited = HashSet::from([root.uid()]);
    let mut stack = vec![root];
    while let Some(cur) = stack.pop() {
        for edge in cur.deps().keys().filter(|e| blocking(e.kind())) {
            if let Some(target) = st.target(edge.to())
                && (!st.is_done(target) || closed.contains(&target.uid()))
            {
                return true;
            }
        }
        for parent in st.parents_of(cur) {
            if (!st.is_done(parent) || closed.contains(&parent.uid()))
                && visited.insert(parent.uid())
            {
                stack.push(parent);
            }
        }
    }
    false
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
