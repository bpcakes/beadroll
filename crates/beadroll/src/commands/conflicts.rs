mod resolve;

use beadroll_core::event::Field;
use beadroll_core::id::EventId;
use beadroll_core::json::{self, Fields, Format, Object, Value};
use beadroll_core::query::Alternative;
use beadroll_core::state::Issue;
use beadroll_core::text::str_of;
use beadroll_store::view_selecting;

use super::{Context, Failure, Line, Outcome, Tone, need_tracker};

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

pub(crate) fn conflicts(ctx: &Context<'_>) -> Result<Outcome, Failure> {
    let (st, disputed_uids) = view_selecting(ctx.ws, |st| {
        need_tracker(st)?;
        let uids: Vec<EventId> = st
            .issues_by_key()
            .into_iter()
            .filter(|issue| !st.disputed_fields(issue).is_empty())
            .map(Issue::uid)
            .collect();
        Ok::<_, Failure>((uids.clone(), uids))
    })?;
    if disputed_uids.is_empty() {
        let result = Fields::new()
            .with("conflicts", Value::Array(Vec::new()))
            .with("count", 0_i64)
            .into_value();
        return Ok(Outcome::new(result, vec!["No conflicts"]).answered_from(st));
    }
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
            let shown: Vec<String> = alts.iter().map(format_alt).collect();
            lines.push(Line::toned(
                Tone::Warning,
                format!("  ⚠ {}: {}", field.name(), shown.join(" | ")),
            ));
        }
        rows.push(ConflictedIssue {
            id: issue.key().to_owned(),
            uid: issue.uid().to_string(),
            title: issue.title().to_owned(),
            fields: found,
        });
    }
    if lines.is_empty() {
        lines.push("No conflicts".into());
    }
    let count = rows.len() as i64;
    let result = Fields::new()
        .with("conflicts", rows)
        .with("count", count)
        .into_value();
    Ok(Outcome::new(result, lines).answered_from(st))
}

fn format_alt(alt: &Alternative) -> String {
    let shown = json::write(&alt.value, Format::COMPACT).unwrap_or_else(|_| str_of(&alt.value));
    let reason = match &alt.close_reason {
        Some(reason) => format!(" ({})", str_of(reason)),
        None => String::new(),
    };
    format!("{shown}{reason} by {} [{}]", alt.by, alt.event)
}
