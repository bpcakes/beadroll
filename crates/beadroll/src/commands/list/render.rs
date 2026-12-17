use std::collections::HashMap;

use beadroll_core::id::EventId;
use beadroll_core::json::{Object, SpacedRows, Value};
use beadroll_core::query::IssueLeverage;
use beadroll_core::state::{Issue, State};
use beadroll_core::view::Brief;

use super::landed::{LandedReady, LandedReadySet};
use crate::commands::{Failure, Line, Reply, Tone, counted, row, say_not_shown};

pub(super) fn human(
    st: &State,
    items: &[&Issue],
    left_out: usize,
    empty: &str,
    metrics: Option<&HashMap<EventId, IssueLeverage>>,
    landed: Option<&LandedReadySet>,
    excluded_count: usize,
) -> Reply {
    let mut lines = Vec::with_capacity(items.len());
    for issue in items {
        let mut line = row(st, issue);
        if let Some(info) = metrics.and_then(|all| all.get(&issue.uid()))
            && let Some(tag) = leverage_tag(issue, info)
        {
            line.push(Tone::Dim, format!("  [{tag}]"));
        }
        if let Some(entry) = landed.and_then(|all| all.get(issue.uid())) {
            let tag = match &entry.merge_commit {
                Some(sha) => format!("  [landed: {}]", sha.get(..7).unwrap_or(sha)),
                None => "  [landed]".to_owned(),
            };
            line.push(Tone::Warning, tag);
        }
        lines.push(line);
    }
    if lines.is_empty() {
        lines.push(empty.into());
    }
    say_not_shown(&mut lines, items.len(), left_out, "issue", "issues");
    if excluded_count > 0 {
        let pronoun = if excluded_count == 1 { "it" } else { "them" };
        lines.push(Line::toned(
            Tone::Dim,
            format!(
                "{} excluded by config (--include-excluded shows {pronoun})",
                counted(excluded_count, "ready issue", "ready issues"),
            ),
        ));
    }
    if let Some(landed) = landed.filter(|all| !all.is_empty()) {
        lines.push(Line::toned(
            Tone::Dim,
            format!(
                "{} above already merged into {}; verify and close: bead close ID -r \"what was \
                 done\"",
                counted(landed.len(), "issue", "issues"),
                landed.default_branch(),
            ),
        ));
    }
    Reply::new(Value::Null, lines)
}

pub(super) fn json(
    st: &State,
    items: &[&Issue],
    projected: Option<&[String]>,
    metrics: Option<&HashMap<EventId, IssueLeverage>>,
    landed: Option<&LandedReadySet>,
    page: Option<Object>,
) -> Result<Reply, Failure> {
    let columns: Vec<_> = match projected {
        Some(names) => names.iter().map(String::as_str).collect(),
        None => Brief::FIELD_NAMES
            .iter()
            .copied()
            .chain(metrics.map(|_| "leverage"))
            .chain(landed.filter(|all| !all.is_empty()).map(|_| "landed"))
            .collect(),
    };
    let rows = SpacedRows::encode(
        items,
        &columns,
        |issue, name| match name {
            "leverage" => metrics
                .and_then(|all| all.get(&issue.uid()))
                .map(Value::from),
            "landed" => landed
                .and_then(|all| all.get(issue.uid()))
                .map(LandedReady::to_value),
            _ => st.brief_field(issue, name),
        },
        page.map(|fields| ("issues", fields)),
    )?;
    Ok(Reply::rows(rows))
}

pub(crate) fn leverage_tag(issue: &Issue, info: &IssueLeverage) -> Option<String> {
    let mut parts = Vec::new();
    if info.effective_priority < issue.priority() {
        parts.push(format!("eff P{}", info.effective_priority));
    }
    if info.unblocks_now > 0 {
        parts.push(format!("unblocks {}", info.unblocks_now));
    } else if info.unblocks_transitive > 0 {
        parts.push(format!("downstream {}", info.unblocks_transitive));
    }
    if let Some(remaining) = info.epic_remaining {
        if remaining == 0 {
            parts.push("ready to close".to_owned());
        } else {
            parts.push(format!("{remaining} left in epic"));
        }
    }
    (!parts.is_empty()).then(|| parts.join(" · "))
}
