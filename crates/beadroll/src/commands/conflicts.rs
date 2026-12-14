mod resolve;

use std::fmt::Write as _;

use beadroll_core::event::Field;
use beadroll_core::json::{self, Fields, Format, Object, Value};
use beadroll_core::query::Alternative;
use beadroll_core::state::Issue;
use beadroll_core::text::str_of;

use super::{Context, Failure, Line, Reply, Tone};

pub(crate) use resolve::{ResolveArgs, resolve};

struct ConflictedIssue {
    id: String,
    uid: String,
    title: String,
    fields: Vec<(Field, Vec<Alternative>)>,
}

impl From<ConflictedIssue> for Value {
    fn from(item: ConflictedIssue) -> Value {
        let fields: Object = item
            .fields
            .into_iter()
            .map(|(field, alts)| (field.name().to_owned(), Value::from(alts)))
            .collect();
        Fields::new()
            .with("id", item.id)
            .with("uid", item.uid)
            .with("title", item.title)
            .with("fields", fields)
            .into_value()
    }
}

pub(crate) fn conflicts(ctx: &Context<'_>) -> Result<Reply, Failure> {
    let (st, disputed_uids) = ctx.select_issues(|st| {
        Ok(st
            .issues_by_key()
            .into_iter()
            .filter(|issue| !st.disputed_fields(issue).is_empty())
            .map(Issue::uid)
            .collect())
    })?;
    let mut rows = Vec::with_capacity(disputed_uids.len());
    let mut lines = Vec::new();
    for uid in disputed_uids {
        let Some(issue) = st.issue(uid) else {
            continue;
        };
        let hydrated = issue.hydrated()?;
        let found = st.conflicts(hydrated);
        if found.is_empty() {
            continue;
        }
        lines.push(
            Line::toned(Tone::Id, issue.key()).with(Tone::Plain, format!(" · {}", issue.title())),
        );
        for (field, alts) in &found {
            let shown = alternatives(alts, AlternativeStyle::WithEvent);
            lines.push(Line::toned(
                Tone::Warning,
                format!("  ⚠ {}: {shown}", field.name()),
            ));
        }
        rows.push(ConflictedIssue {
            id: issue.key().to_owned(),
            uid: issue.uid().to_string(),
            title: issue.title().to_owned(),
            fields: found,
        });
    }
    Ok(Reply::counted_rows("conflicts", rows, lines, "No conflicts").answered_from(st))
}

pub(super) enum AlternativeStyle {
    Inline,
    WithEvent,
}

fn compact_value(value: &Value) -> String {
    json::write(value, Format::COMPACT).unwrap_or_else(|_| str_of(value))
}

pub(super) fn alternatives(options: &[Alternative], style: AlternativeStyle) -> String {
    let mut shown = String::new();
    for (index, alt) in options.iter().enumerate() {
        if index > 0 {
            shown.push_str(" | ");
        }
        let value = match style {
            AlternativeStyle::Inline => json::write(&alt.value, Format::COMPACT)
                .unwrap_or_else(|_| format!("{:?}", alt.value)),
            AlternativeStyle::WithEvent => compact_value(&alt.value),
        };
        shown.push_str(&value);
        if let Some(reason) = &alt.close_reason {
            let _ = write!(shown, " ({})", str_of(reason));
        }
        let _ = write!(shown, " by {}", alt.by);
        if let AlternativeStyle::WithEvent = style {
            let _ = write!(shown, " [{}]", alt.event);
        }
    }
    shown
}
