use std::collections::HashMap;

use beadroll_core::id::EventId;
use beadroll_core::json::{Fields, Object, Value};
use beadroll_core::query::IssueLeverage;
use beadroll_core::state::{Issue, State};

use crate::commands::{Reply, Tone, row, say_not_shown};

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
) -> Value {
    let mut values = Vec::with_capacity(items.len());
    for issue in items {
        let leverage = metrics.and_then(|all| all.get(&issue.uid()));
        let fields = match projected {
            None => st
                .brief(issue)
                .into_fields()
                .with_some("leverage", leverage),
            Some(names) => {
                let mut fields = Fields::from_object(Object::with_capacity(names.len()));
                for name in names {
                    let value = match name.as_str() {
                        "leverage" => leverage.map(Value::from),
                        _ => st.brief_field(issue, name),
                    };
                    fields.set_some(name, value);
                }
                fields
            }
        };
        values.push(fields.into_value());
    }
    Value::Array(values)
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
