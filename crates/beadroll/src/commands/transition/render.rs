use std::ffi::OsStr;

use beadroll_core::json::{Fields, Value};
use beadroll_core::query::EpicProgress;
use beadroll_core::state::{State, Target};
use beadroll_core::view::Brief;

use super::super::{Failure, Line, Tone, issue_line, resolve_uid};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RowState {
    Changed,
    Already,
    ChangedDuringSync,
    Waiting,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum LinkDisplay {
    Include,
    Omit,
}

#[derive(Clone, Copy)]
pub(super) struct TransitionWords {
    pub(super) verb: &'static str,
    pub(super) status: &'static str,
    pub(super) past: &'static str,
}

struct Link {
    from: String,
    to: String,
    kind: &'static str,
}

impl From<Link> for Value {
    fn from(link: Link) -> Value {
        Fields::new()
            .with("issue_id", link.from)
            .with("depends_on_id", link.to)
            .with("type", link.kind)
            .into_value()
    }
}

pub(super) struct TransitionItem {
    pub(super) brief: Brief,
    link: Option<Link>,
    pub(super) unpublished: Option<String>,
    pub(super) superseded: Option<String>,
    pub(super) unchanged: Option<String>,
    pub(super) waiting: Option<bool>,
    pub(super) unblocked: Vec<Brief>,
    pub(super) epic_progress: Vec<EpicProgress>,
}

impl From<TransitionItem> for Value {
    fn from(item: TransitionItem) -> Value {
        item.brief
            .into_fields()
            .with_some("link", item.link)
            .with_some("unpublished", item.unpublished)
            .with_some("superseded", item.superseded)
            .with_some("unchanged", item.unchanged)
            .with_some("waiting", item.waiting)
            .with_non_empty("unblocked", item.unblocked)
            .with_non_empty("epic_progress", item.epic_progress)
            .into_value()
    }
}

pub(super) fn items_of(
    st: &State,
    plan: &super::Plan,
    display: LinkDisplay,
) -> Result<Vec<TransitionItem>, Failure> {
    plan.issues
        .iter()
        .map(|uid| {
            let link = match (display, &plan.link) {
                (LinkDisplay::Include, Some(link)) => {
                    let from = resolve_uid(st, link.from)?;
                    let to = resolve_uid(st, link.to)?;
                    from.deps()
                        .contains(&Target::Id(link.to), link.kind)
                        .then(|| Link {
                            from: from.key().to_owned(),
                            to: to.key().to_owned(),
                            kind: link.kind,
                        })
                }
                _ => None,
            };
            Ok(TransitionItem {
                brief: st.brief(resolve_uid(st, *uid)?),
                link,
                unpublished: None,
                superseded: None,
                unchanged: None,
                waiting: None,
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
            RowState::Waiting => {
                item.waiting = Some(true);
                notes.push(format!(
                    "! {}: change recorded but waiting for missing causal dependencies (see `bead \
                     info`)",
                    item.brief.id
                ));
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
            if row == RowState::Waiting {
                return Line::from(format!(
                    "{} (waiting)",
                    issue_line("Recorded", &item.brief.id, &item.brief.title_text())
                ));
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
    if let Some(link) = items.first().and_then(|item| item.link.as_ref()) {
        lines.push(Line::from(format!(
            "{} {} {}",
            link.from, link.kind, link.to
        )));
    }
    lines.extend(
        notes
            .into_iter()
            .map(|note| Line::toned(Tone::Warning, note)),
    );
    lines
}
