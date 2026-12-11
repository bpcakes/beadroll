use std::ffi::OsStr;

use beadroll_core::id::EventId;
use beadroll_core::json::Value;
use beadroll_core::query::EpicProgress;
use beadroll_core::state::{Issue, State};
use beadroll_core::view::Brief;

use super::super::{Failure, Line, Tone, issue_line, issue_not_found};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RowState {
    Changed,
    Already,
    ChangedDuringSync,
}

#[derive(Clone, Copy)]
pub(super) struct TransitionWords {
    pub(super) verb: &'static str,
    pub(super) status: &'static str,
    pub(super) past: &'static str,
}

pub(super) struct TransitionItem {
    pub(super) brief: Brief,
    pub(super) unpublished: Option<String>,
    pub(super) superseded: Option<String>,
    pub(super) unchanged: Option<String>,
    pub(super) unblocked: Vec<Brief>,
    pub(super) epic_progress: Vec<EpicProgress>,
}

impl From<TransitionItem> for Value {
    fn from(item: TransitionItem) -> Value {
        item.brief
            .into_fields()
            .with_some("unpublished", item.unpublished)
            .with_some("superseded", item.superseded)
            .with_some("unchanged", item.unchanged)
            .with_non_empty("unblocked", item.unblocked)
            .with_non_empty("epic_progress", item.epic_progress)
            .into_value()
    }
}

pub(super) fn known(st: &State, uid: EventId) -> Result<&Issue, Failure> {
    st.issue(uid)
        .ok_or_else(|| issue_not_found(uid.to_string().as_bytes()))
}

pub(super) fn items_of(st: &State, issues: &[EventId]) -> Result<Vec<TransitionItem>, Failure> {
    issues
        .iter()
        .map(|uid| {
            Ok(TransitionItem {
                brief: st.brief(known(st, *uid)?),
                unpublished: None,
                superseded: None,
                unchanged: None,
                unblocked: Vec::new(),
                epic_progress: Vec::new(),
            })
        })
        .collect()
}

pub(super) fn left_as_they_are(count: usize) -> String {
    match count {
        1 => "1 issue beneath was already closed or deleted: left as it is".to_owned(),
        n => format!("{n} issues beneath were already closed or deleted: left as they are"),
    }
}

pub(super) fn answer(
    items: &mut [TransitionItem],
    rows: &[RowState],
    words: TransitionWords,
    reason: Option<&OsStr>,
    mut notes: Vec<String>,
) -> Vec<Line> {
    for (item, &row) in items.iter_mut().zip(rows) {
        if item.superseded.is_some() {
            continue;
        }
        match row {
            RowState::Changed => {}
            RowState::Already => {
                item.unchanged = Some(format!("already {}", words.past));
                if reason.is_some_and(|r| !r.is_empty()) {
                    notes.push(format!(
                        "{} was already {}: the reason given is not recorded",
                        item.brief.id, words.past
                    ));
                }
            }
            RowState::ChangedDuringSync => {
                item.unchanged = Some("changed during sync".to_owned());
            }
        }
    }
    let mut lines: Vec<Line> = items
        .iter()
        .zip(rows)
        .map(|(item, &row)| {
            if row == RowState::ChangedDuringSync && item.unchanged.is_some() {
                return Line::toned(
                    Tone::Warning,
                    format!(
                        "! {}",
                        issue_line("Skipped", &item.brief.id, &item.brief.title_text())
                    ),
                );
            }
            let done = match item.unchanged {
                Some(_) => format!("Already {}", words.past),
                None => words.verb.to_owned(),
            };
            Line::from(format!(
                "✓ {}",
                issue_line(&done, &item.brief.id, &item.brief.title_text())
            ))
        })
        .collect();
    lines.extend(
        notes
            .into_iter()
            .map(|note| Line::toned(Tone::Warning, note)),
    );
    lines
}
