use beadroll_core::code::Code;
use beadroll_core::event::{DONE, Field, PARENT_CHILD, status};
use beadroll_core::json::{Int, Value};
use beadroll_core::op::IntegerField;
use beadroll_core::query::Readiness;
use beadroll_core::state::{Issue, State, Target};

use std::ffi::OsString;

use super::args::{parse_priority_arg, resolve_arg};
use super::statuses::EVERY_STATUS;
use super::{Failure, Line, Tone, holds_nothing, split_list};

#[derive(Default)]
pub(crate) struct Filters {
    pub(crate) status: Vec<String>,
    pub(crate) all: bool,
    pub(crate) deferred: bool,
    pub(crate) issue_type: Vec<String>,
    pub(crate) label: Vec<String>,
    pub(crate) priority: Option<OsString>,
    pub(crate) assignee: Option<String>,
    pub(crate) title_contains: Option<String>,
    pub(crate) id: Vec<String>,
    pub(crate) parent: Option<OsString>,
    pub(crate) unmatched: bool,
}

pub(crate) fn select<'s>(st: &'s State, filters: &Filters) -> Result<Vec<&'s Issue>, Failure> {
    let mut items = matching(st, filters)?;
    beadroll_core::query::sort_for_listing(&mut items);
    Ok(items)
}

pub(super) fn matching<'s>(st: &'s State, filters: &Filters) -> Result<Vec<&'s Issue>, Failure> {
    if filters.assignee.as_deref().is_some_and(holds_nothing) {
        return Err(Failure::new(Code::Validation, "--assignee needs a name"));
    }
    let statuses = split_list(&filters.status);
    let every_status = statuses.iter().any(|s| s == EVERY_STATUS);
    let parent = match &filters.parent {
        Some(key) => Some(Target::Id(resolve_arg(st, key)?.uid())),
        None => None,
    };
    let types = split_list(&filters.issue_type);
    let labels = split_list(&filters.label);
    let ids = split_list(&filters.id);
    let priority = match &filters.priority {
        Some(priority) => Some(IntegerField::from(parse_priority_arg(priority)?)),
        None => None,
    };
    if filters.unmatched {
        return Ok(Vec::new());
    }
    let mut items = Vec::new();
    for issue in st.issues() {
        let status = issue.status();
        if !statuses.is_empty() && !every_status {
            if !statuses.iter().any(|s| s == status) {
                continue;
            }
        } else if !every_status
            && !filters.all
            && (DONE.contains(&status) || (status == status::DEFERRED && !filters.deferred))
        {
            continue;
        }
        if !filters.issue_type.is_empty() && !types.iter().any(|t| t == issue.issue_type()) {
            continue;
        }
        if !filters.label.is_empty() && !labels.iter().all(|l| issue.labels().contains(l)) {
            continue;
        }
        if (priority.as_ref()).is_some_and(|priority| issue.priority() != *priority) {
            continue;
        }
        if let Some(assignee) = filters.assignee.as_ref() {
            let held = issue
                .read_field(Field::Assignee)?
                .filter(|value| **value != Value::Null);
            if held != Some(&Value::from(assignee.as_str())) {
                continue;
            }
        }
        if let Some(needle) = filters.title_contains.as_ref().filter(|n| !n.is_empty())
            && !issue
                .title()
                .to_lowercase()
                .contains(&needle.to_lowercase())
        {
            continue;
        }
        if !filters.id.is_empty() && !ids.iter().any(|id| id == issue.key()) {
            continue;
        }
        if let Some(parent) = &parent
            && !issue.deps().contains(parent, PARENT_CHILD)
        {
            continue;
        }
        items.push(issue);
    }
    Ok(items)
}

pub(crate) fn first<T>(items: Vec<T>, limit: &Int) -> (Vec<T>, usize) {
    let limit = limit.as_i128();
    let len = items.len();
    let keep = match limit {
        0 => len,
        ..0 => len.saturating_sub(usize::try_from(limit.unsigned_abs()).unwrap_or(usize::MAX)),
        _ => usize::try_from(limit).map_or(len, |limit| limit.min(len)),
    };
    (items.into_iter().take(keep).collect(), len - keep)
}

pub(crate) struct Listed {
    pub(crate) issues: Vec<Value>,
    pub(crate) lines: Vec<Line>,
}

pub(crate) fn listed(st: &State, issues: &[&Issue], empty: &str) -> Listed {
    let briefs: Vec<Value> = issues.iter().map(|i| Value::from(st.brief(i))).collect();
    let mut lines: Vec<Line> = issues.iter().map(|i| row(st, i)).collect();
    if lines.is_empty() {
        lines.push(empty.into());
    }
    Listed {
        issues: briefs,
        lines,
    }
}

pub(crate) fn nothing_ready<'a>(
    held: &Readiness<'_>,
    open: impl Iterator<Item = &'a Issue>,
) -> String {
    let mut blocked = 0_usize;
    let mut claimed = 0_usize;
    let mut neither = 0_usize;
    for issue in open {
        let waits = held.is_blocked(issue);
        let owned = issue.claim().is_some() || !issue.provisional_claims().is_empty();
        blocked += usize::from(waits);
        claimed += usize::from(owned);
        neither += usize::from(!waits && !owned);
    }
    let reasons = [
        (blocked, "blocked (bead blocked)"),
        (claimed, "held (bead claims)"),
        (neither, "not open or disputed (bead list)"),
    ];
    let reasons: Vec<String> = (reasons.iter())
        .filter(|(count, _)| *count > 0)
        .map(|(count, what)| format!("{count} {what}"))
        .collect();
    if reasons.is_empty() {
        return "Nothing is ready".to_owned();
    }
    format!("Nothing is ready: {}", reasons.join(", "))
}

pub(crate) fn row(st: &State, issue: &Issue) -> Line {
    let row = st.row(issue);
    let mut line = Line::new()
        .with(Tone::of_status(&row.status), row.icon)
        .with(Tone::Plain, " ")
        .with(Tone::Id, row.key)
        .with(Tone::Plain, " ")
        .with(
            Tone::of_priority(&row.priority),
            format!("[P{}]", row.priority),
        )
        .with(Tone::Plain, " ")
        .with(Tone::Dim, format!("[{}]", row.kind))
        .with(Tone::Plain, " - ")
        .with(Tone::Plain, row.title);
    if let Some(who) = row.assignee {
        line.push(Tone::Who, format!(" @{who}"));
    }
    if let Some(branch) = row.branch {
        line.push(Tone::Dim, format!(" ({branch})"));
    }
    if !row.disputed.is_empty() {
        line.push(
            Tone::Warning,
            format!(" ⚠ conflict: {}", row.disputed.join(", ")),
        );
    }
    line
}
