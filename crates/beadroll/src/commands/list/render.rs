use std::collections::HashMap;

use beadroll_core::id::EventId;
use beadroll_core::json::{Object, SpacedRows, Value};
use beadroll_core::query::IssueLeverage;
use beadroll_core::state::{Issue, State};
use beadroll_core::view::Brief;

use crate::commands::{Failure, Reply, Tone, row, say_not_shown};

pub(super) fn human(
    st: &State,
    items: &[&Issue],
    left_out: usize,
    empty: &str,
    metrics: Option<&HashMap<EventId, IssueLeverage>>,
) -> Reply {
    let mut lines = Vec::with_capacity(items.len());
    for issue in items {
        let mut line = row(st, issue);
        if let Some(info) = metrics.and_then(|all| all.get(&issue.uid()))
            && let Some(tag) = leverage_tag(issue, info)
        {
            line.push(Tone::Dim, format!("  [{tag}]"));
        }
        lines.push(line);
    }
    if lines.is_empty() {
        lines.push(empty.into());
    }
    say_not_shown(&mut lines, items.len(), left_out, "issue", "issues");
    Reply::new(Value::Null, lines)
}

pub(super) fn json(
    st: &State,
    items: &[&Issue],
    projected: Option<&[String]>,
    metrics: Option<&HashMap<EventId, IssueLeverage>>,
    page: Option<Object>,
) -> Result<Reply, Failure> {
    let columns: Vec<_> = match projected {
        Some(names) => names.iter().map(String::as_str).collect(),
        None => Brief::FIELD_NAMES
            .iter()
            .copied()
            .chain(metrics.map(|_| "leverage"))
            .collect(),
    };
    let rows = SpacedRows::encode(
        items,
        &columns,
        |issue, name| match name {
            "leverage" => metrics
                .and_then(|all| all.get(&issue.uid()))
                .map(Value::from),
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
