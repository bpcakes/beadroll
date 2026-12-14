use std::borrow::Cow;
use std::collections::BTreeMap;

use beadroll_core::journal::Event;
use beadroll_core::json::Value;
use beadroll_core::op::Op;
use beadroll_core::state::{Issue, State, Target};
use beadroll_core::text::str_of;
use beadroll_core::view::icon;

use super::{RecapEvent, RecapRow};
use crate::commands::{Line, Tone};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Layout {
    Events,
    Issues,
    Full,
}

impl Layout {
    pub(crate) const NAMES: [&'static str; 3] = ["events", "issues", "full"];

    pub(crate) fn named(name: &str) -> Option<Layout> {
        match name {
            "events" => Some(Layout::Events),
            "issues" => Some(Layout::Issues),
            "full" => Some(Layout::Full),
            _ => None,
        }
    }
}

pub(super) fn activity(layout: Layout, rows: &[RecapRow<'_>], st: &State) -> Vec<Line> {
    match layout {
        _ if rows.is_empty() => vec!["  No new activity".into()],
        Layout::Events => (rows.iter())
            .map(|row| Line::toned(Tone::Plain, "  ").then(row.line.clone()))
            .collect(),
        Layout::Issues => issue_lines(rows, st),
        Layout::Full => (rows.iter())
            .flat_map(|row| full_lines(&row.entry))
            .collect(),
    }
}

pub(super) fn time(at: &str) -> String {
    at.chars().take(19).collect()
}

fn issue_lines(rows: &[RecapRow<'_>], st: &State) -> Vec<Line> {
    let mut issues: Vec<(Option<&Target>, Vec<usize>)> = Vec::new();
    let mut found: BTreeMap<Option<&Target>, usize> = BTreeMap::new();
    for (at, row) in rows.iter().enumerate() {
        let index = *found.entry(row.event.issue()).or_insert_with(|| {
            issues.push((row.event.issue(), Vec::new()));
            issues.len() - 1
        });
        if let Some((_, ats)) = issues.get_mut(index) {
            ats.push(at);
        }
    }
    issues.sort_by_key(|(_, ats)| ats.last().copied());
    let mut lines = Vec::with_capacity(issues.len());
    for (uid, ats) in issues {
        let events: Vec<&Event> = (ats.iter().filter_map(|at| rows.get(*at)))
            .map(|row| row.event)
            .collect();
        let issue = uid.and_then(|to| st.target(to));
        let status = issue.map_or("", Issue::status);
        let key = uid.map_or(Cow::Borrowed("-"), |to| st.target_key(to));
        let mut line = Line::toned(Tone::Plain, "  ")
            .with(Tone::of_status(status), icon(status))
            .with(Tone::Plain, " ")
            .with(Tone::Id, key)
            .with(Tone::Plain, format!("  {}", issue.map_or("", Issue::title)))
            .with(Tone::Plain, format!("  {}", happened(&events)));
        if let Some(row) = ats.last().and_then(|at| rows.get(*at)) {
            line.push(Tone::Who, format!("  {}", who(&row.entry)));
            line.push(
                Tone::Dim,
                format!("  {}", time(non_empty(&row.entry.base.at))),
            );
        }
        lines.push(line);
    }
    lines
}

fn happened(events: &[&Event]) -> String {
    let mut changes = Vec::new();
    let mut comments = 0;
    let mut edits = 0;
    let mut others = 0;
    for event in events {
        let change = match event.op() {
            Op::Create(create) if create.imported => "imported",
            Op::Create(_) => "created",
            Op::Claim(claim) if claim.provisional() => "claimed provisionally",
            Op::Claim(claim) if claim.takeover_of().is_some() => "taken over",
            Op::Claim(_) => "claimed",
            Op::Release(_) => "released",
            Op::Close(_) => "closed",
            Op::Reopen { .. } => "reopened",
            Op::Delete(_) => "deleted",
            Op::Comment { .. } => {
                comments += 1;
                continue;
            }
            Op::Set(_)
            | Op::DepAdd { .. }
            | Op::DepRemove { .. }
            | Op::LabelAdd(_)
            | Op::LabelRemove(_)
            | Op::LabelSet(_) => {
                edits += 1;
                continue;
            }
            _ => {
                others += 1;
                continue;
            }
        };
        if changes.last() != Some(&change) {
            changes.push(change);
        }
    }
    let mut parts: Vec<String> = changes.into_iter().map(str::to_owned).collect();
    for (n, what) in [
        (comments, "comment"),
        (edits, "edit"),
        (others, "other event"),
    ] {
        match n {
            0 => {}
            1 => parts.push(format!("1 {what}")),
            n => parts.push(format!("{n} {what}s")),
        }
    }
    parts.join(", ")
}

fn who(row: &RecapEvent) -> String {
    let who = if row.base.name.truthy() {
        str_of(&row.base.name)
    } else {
        let agent = if row.base.agent.truthy() {
            str_of(&row.base.agent)
        } else {
            "?".to_owned()
        };
        let thread: String = value_text(&row.base.thread).chars().take(8).collect();
        format!("{agent} {thread}")
    };
    format!("{} {who}", non_empty(&row.base.machine))
}

fn non_empty(text: &str) -> &str {
    if text.is_empty() { "-" } else { text }
}

fn value_text(value: &Value) -> String {
    if value.truthy() {
        str_of(value)
    } else {
        "-".to_owned()
    }
}

fn full_lines(row: &RecapEvent) -> Vec<Line> {
    let machine = non_empty(&row.machine_id);
    let alias = match non_empty(&row.base.machine) {
        alias if alias != machine => format!(" ({alias})"),
        _ => String::new(),
    };
    let title = row.title.as_deref().map_or("-", non_empty);
    vec![
        Line::new()
            .with(Tone::Dim, format!("  {}  ", non_empty(&row.base.at)))
            .with(Tone::Id, value_text(&row.base.issue))
            .with(Tone::Plain, format!("  {title}")),
        Line::from(format!("    {}", non_empty(&row.summary))),
        Line::toned(
            Tone::Who,
            format!(
                "    machine={machine}{alias} agent={} thread={} name={}",
                value_text(&row.base.agent),
                value_text(&row.base.thread),
                value_text(&row.base.name)
            ),
        ),
        Line::from(format!(
            "    branch={} commit={}",
            value_text(&row.base.branch),
            value_text(&row.commit)
        )),
    ]
}
