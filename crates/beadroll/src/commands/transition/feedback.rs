use std::collections::HashSet;

use beadroll_core::event::Field;
use beadroll_core::id::EventId;
use beadroll_core::query::{BeforeClose, EpicProgress, SortOrder};
use beadroll_core::state::{Issue, State};
use beadroll_core::text::str_of;
use beadroll_core::view::Brief;
use beadroll_store::view_outline;

use super::WrittenTransition;
use super::render::RowState;
use crate::commands::publish::Verification;
use crate::commands::{Context, Failure, Line};

const UNBLOCKED_NAMED: usize = 5;

pub(super) fn excluded_from(checks: &Verification) -> HashSet<EventId> {
    let mut excluded: HashSet<EventId> = checks.superseded.keys().copied().collect();
    let disputed = (checks.disputed.iter()).filter(|(_, field)| *field == Field::Status);
    excluded.extend(disputed.map(|&(uid, _)| uid));
    excluded
}

pub(super) fn has_close_candidates(written: &WrittenTransition) -> bool {
    written
        .before_close
        .as_ref()
        .is_some_and(BeforeClose::has_candidates)
}

pub(super) fn finalize_close_feedback(
    ctx: &Context<'_>,
    written: &mut WrittenTransition,
    cached_state: Option<&State>,
    excluded: &HashSet<EventId>,
) -> Result<(), Failure> {
    if !has_close_candidates(written) || written.changed.is_empty() {
        return Ok(());
    }
    match cached_state {
        Some(st) => apply_close_feedback(st, written, excluded),
        None => {
            let st = view_outline(ctx.ws)?;
            apply_close_feedback(&st, written, excluded);
        }
    }
    Ok(())
}

pub(super) fn apply_close_feedback(
    st: &State,
    written: &mut WrittenTransition,
    excluded: &HashSet<EventId>,
) {
    let Some(before) = &written.before_close else {
        return;
    };
    let survived = |uid: EventId| {
        before.closes(uid)
            && !excluded.contains(&uid)
            && st.issue(uid).is_some_and(|issue| st.is_done(issue))
    };
    let Some(last_pos) = written
        .plan
        .issues
        .iter()
        .copied()
        .zip(&written.rows)
        .enumerate()
        .rev()
        .find_map(|(pos, (uid, &row))| (row == RowState::Changed && survived(uid)).then_some(pos))
    else {
        return;
    };
    let kept_closed: Vec<EventId> = written
        .changed
        .iter()
        .copied()
        .filter(|&uid| survived(uid))
        .collect();
    if kept_closed.is_empty() {
        return;
    }
    if !before.has_candidates()
        && st
            .ancestor_epics_of(&kept_closed)
            .into_iter()
            .all(|epic| st.is_done(epic))
    {
        return;
    }
    let readiness = st.readiness();
    let impact = st.close_impact(&readiness, before, &kept_closed);
    let mut newly_ready: Vec<&Issue> = impact
        .unblocked
        .iter()
        .filter_map(|uid| st.issue(*uid))
        .collect();
    if newly_ready.len() > 1 {
        st.leverage_with(&readiness)
            .sort(&mut newly_ready, SortOrder::Leverage);
    }
    let unblocked: Vec<Brief> = newly_ready.iter().map(|i| st.brief(i)).collect();
    if let Some(slot) = written.items.get_mut(last_pos) {
        slot.unblocked = unblocked.clone();
        slot.epic_progress = impact.epic_progress.clone();
    }
    written.unblocked = unblocked;
    written.epic_progress = impact.epic_progress;
}

pub(super) fn append_close_feedback(
    lines: &mut Vec<Line>,
    unblocked: &[Brief],
    epic_progress: &[EpicProgress],
) {
    let finished: Vec<&EpicProgress> = epic_progress
        .iter()
        .filter(|e| e.ready_to_close())
        .collect();
    let to_work_on: Vec<&Brief> = unblocked
        .iter()
        .filter(|brief| finished.iter().all(|epic| epic.id != brief.id))
        .collect();
    if !to_work_on.is_empty() {
        let mut names: Vec<String> = to_work_on
            .iter()
            .take(UNBLOCKED_NAMED)
            .map(|b| format!("{} [P{}] {}", b.id, str_of(&b.priority), b.title_text()))
            .collect();
        let extra = to_work_on.len().saturating_sub(UNBLOCKED_NAMED);
        if extra > 0 {
            names.push(format!("and {extra} more"));
        }
        lines.push(Line::from(format!(
            "Unblocked (now ready): {}",
            names.join(", ")
        )));
    }
    for epic in finished {
        lines.push(Line::from(format!(
            "Epic {}: all {} children done — ready to close ({})",
            epic.id, epic.total, epic.title
        )));
    }
}
