use std::ffi::OsString;

use beadroll_core::event::{Field, status};
use beadroll_core::id::EventId;
use beadroll_core::json::{self, Fields, Format, Value};
use beadroll_core::op::IntegerField;
use beadroll_core::state::{HydratedIssue, Issue};
use beadroll_core::text::str_of;
use beadroll_core::view::{Detail, Merged, icon};
use beadroll_store::{merged_into_default, view_selecting};

use super::{
    Context, DETAIL_FIELDS, Failure, Line, Lookup, Outcome, ProjectTarget, Tone, issue_not_found,
    need_tracker, parse_fields, written,
};

pub(crate) struct ShownItem {
    pub(crate) detail: Detail,
}

impl ShownItem {
    pub(crate) fn from_hydrated(detail: Detail, _hydrated: HydratedIssue<'_>) -> ShownItem {
        ShownItem { detail }
    }

    pub(crate) fn into_fields(self) -> Fields {
        self.detail.into_fields()
    }

    pub(crate) fn into_value(self) -> Value {
        self.into_fields().into_value()
    }
}

pub(crate) fn show(
    ctx: &Context<'_>,
    ids: &[OsString],
    fields: &[OsString],
    lookup: Lookup,
) -> Result<Outcome, Failure> {
    let projected = parse_fields(fields, DETAIL_FIELDS)?;
    let targets = lookup.parse_all(ids)?;
    let (st, uids) = view_selecting(ctx.ws, |st| {
        need_tracker(st)?;
        let uids: Vec<EventId> = targets
            .iter()
            .map(|target| target.resolve(st).map(Issue::uid))
            .collect::<Result<Vec<_>, _>>()?;
        Ok::<_, Failure>((uids.clone(), uids))
    })?;
    let issues: Vec<&Issue> = uids
        .iter()
        .map(|&uid| {
            st.issue(uid)
                .ok_or_else(|| issue_not_found(uid.to_string().as_bytes()))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let details = st.details_of(issues.iter().copied());
    let closing: Vec<Option<String>> = issues.iter().map(|issue| closing_commit(issue)).collect();
    let asked: Vec<&str> = closing.iter().flatten().map(String::as_str).collect();
    let mut merged = merged_into_default(&ctx.ws.settings, &asked)?.into_iter();
    let mut result = Vec::with_capacity(issues.len());
    let mut lines = Vec::new();
    for (at, issue) in issues.into_iter().enumerate() {
        let hydrated = issue.hydrated()?;
        let mut detail = details.of(hydrated);
        if closing[at].is_some() && detail.closed_on.is_some() {
            detail.merged = Some(match merged.next().flatten() {
                Some(true) => Merged::Yes,
                Some(false) => Merged::No,
                None => Merged::Unknown,
            });
        }
        let shown = ShownItem::from_hydrated(detail, hydrated);
        lines.extend(lines_of_shown(&shown));
        result.push(shown.into_value());
    }
    Ok(Outcome::new(Value::Array(result), lines)
        .projected(projected, ProjectTarget::Root)
        .answered_from(st))
}

fn closing_commit(issue: &Issue) -> Option<String> {
    let place = issue.closed_on().filter(|place| place.truthy())?;
    let commit = (place.get("commit"))
        .filter(|commit| commit.truthy())
        .map(str_of);
    (issue.status() == status::CLOSED).then(|| commit.unwrap_or_default())
}

fn field_text(item: &Detail, name: Field) -> String {
    item.field(name).map(str_of).unwrap_or_default()
}

fn head(text: &str, n: usize) -> String {
    text.chars().take(n).collect()
}

fn or(value: Option<&Value>, default: &str) -> String {
    value
        .filter(|v| v.truthy())
        .map_or_else(|| default.to_owned(), str_of)
}

pub(super) fn lines_of_shown(shown: &ShownItem) -> Vec<Line> {
    let mut lines = summary(&shown.detail);
    lines.extend(texts(&shown.detail));
    lines.extend(dependencies(&shown.detail).into_iter().map(Line::from));
    lines.extend(comments(&shown.detail));
    lines.extend(losses(&shown.detail).into_iter().map(Line::from));
    lines
}

const INDENT: &str = "  ";

const TEXT_FIELDS: [Field; 7] = [
    Field::Description,
    Field::AcceptanceCriteria,
    Field::Notes,
    Field::Design,
    Field::ExternalRef,
    Field::EstimatedMinutes,
    Field::CloseReason,
];

const WRITTEN: [Field; 5] = [
    Field::Description,
    Field::AcceptanceCriteria,
    Field::Notes,
    Field::Design,
    Field::CloseReason,
];

fn summary(item: &Detail) -> Vec<Line> {
    let status = field_text(item, Field::Status);
    let priority = item
        .field(Field::Priority)
        .and_then(IntegerField::read)
        .map_or_else(String::new, |priority| priority.to_string());
    let first = Line::new()
        .with(Tone::of_status(&status), icon(&status))
        .with(Tone::Plain, " ")
        .with(Tone::Id, item.id.as_str())
        .with(Tone::Plain, " · ")
        .with(Tone::Strong, item.title_text())
        .with(Tone::Plain, "   [")
        .with(Tone::of_priority(&priority), format!("P{priority}"))
        .with(Tone::Plain, " · ")
        .with(Tone::of_status(&status), status.to_uppercase())
        .with(Tone::Plain, "]");
    let mut rest = Vec::new();
    if let Some(place) = &item.where_
        && let Some(branch) = place.get("branch").filter(|b| b.truthy())
    {
        let commit = place.get("commit").map(str_of).unwrap_or_default();
        rest.push(format!(
            "  last worked on branch {} ({})",
            str_of(branch),
            head(&commit, 12)
        ));
    }
    if let Some(closed) = &item.closed_on {
        let merged = match item.merged {
            Some(Merged::Yes) => " · merged into the default branch",
            Some(Merged::No) => " · NOT yet on the default branch",
            Some(Merged::Unknown) | None => "",
        };
        rest.push(format!(
            "  closed on {} at {}{merged}",
            or(closed.get("branch"), "detached HEAD"),
            head(&or(closed.get("commit"), ""), 12)
        ));
    }
    rest.push(format!(
        "  type {} · created {} by {}{}",
        field_text(item, Field::IssueType),
        head(&field_text(item, Field::CreatedAt), 10),
        or(item.field(Field::CreatedBy), "unknown"),
        match item.field(Field::Assignee).filter(|a| a.truthy()) {
            Some(assignee) => format!(" · assignee {}", str_of(assignee)),
            None => String::new(),
        }
    ));
    if let Some(held) = &item.claim {
        let since = held.since();
        let branch = held
            .where_
            .as_deref()
            .and_then(|place| place.get("branch"))
            .filter(|b| b.truthy());
        rest.push(format!(
            "  claimed by {} · generation {} · since {}{}",
            held.owner,
            held.generation,
            head(&since, 16),
            branch.map_or_else(String::new, |b| format!(" · on branch {}", str_of(b)))
        ));
    }
    for pending in &item.unconfirmed {
        rest.push(format!(
            "  {} by {} awaiting the remote's acknowledgement",
            pending.op, pending.by
        ));
    }
    for attempt in &item.provisional_claims {
        rest.push(format!(
            "  provisional claim by {} since {} (not exclusive)",
            attempt.owner,
            head(&attempt.since(), 16)
        ));
    }
    let mut lines = Vec::with_capacity(rest.len() + 1);
    lines.push(first);
    lines.extend(rest.into_iter().map(Line::from));
    lines
}

fn texts(item: &Detail) -> Vec<Line> {
    let mut lines = Vec::new();
    for field in TEXT_FIELDS {
        let Some(value) = item.field(field).filter(|v| v.truthy()) else {
            continue;
        };
        let name = field.name();
        let value = str_of(value);
        if WRITTEN.contains(&field) {
            lines.extend(written(INDENT, &format!("{name}:"), &value));
        } else {
            lines.push(Line::from(format!("{INDENT}{name}: {value}")));
        }
    }
    if !item.labels.is_empty() {
        lines.push(Line::from(format!("  labels: {}", item.labels.join(", "))));
    }
    lines
}

fn dependencies(item: &Detail) -> Vec<String> {
    let mut lines = Vec::new();
    for dep in &item.dependencies {
        lines.push(format!(
            "  depends on ({}): {} [{}] {}",
            dep.dependency_type,
            dep.id,
            str_of(&dep.status),
            str_of(&dep.title)
        ));
    }
    for dep in &item.unresolved_dependencies {
        lines.push(format!(
            "  depends on ({}): {} (not an issue yet)",
            dep.dependency_type, dep.id
        ));
    }
    for dep in &item.dependents {
        lines.push(format!(
            "  needed by ({}): {} [{}] {}",
            dep.dependency_type,
            dep.id,
            str_of(&dep.status),
            str_of(&dep.title)
        ));
    }
    lines
}

fn comments(item: &Detail) -> Vec<Line> {
    let mut lines = Vec::new();
    for comment in &item.comments {
        let said = format!(
            "[{}] {}:",
            head(&or(Some(&comment.created_at), "?"), 16),
            or(Some(&comment.author), "?")
        );
        lines.extend(written(INDENT, &said, &str_of(&comment.text)));
    }
    lines
}

fn losses(item: &Detail) -> Vec<String> {
    let mut lines = Vec::new();
    for (field, options) in &item.conflicts {
        let options: Vec<String> = options
            .iter()
            .map(|o| {
                let shown = json::write(&o.value, Format::COMPACT)
                    .unwrap_or_else(|_| format!("{:?}", o.value));
                let reason = match &o.close_reason {
                    Some(reason) => format!(" ({})", str_of(reason)),
                    None => String::new(),
                };
                format!("{shown}{reason} by {}", o.by)
            })
            .collect();
        lines.push(format!(
            "  ⚠ {} was changed on two machines at once: {}",
            field.name(),
            options.join(" | ")
        ));
    }
    for lost in &item.lost_claims {
        lines.push(format!("  ! claim by {} lost to {}", lost.by, lost.held_by));
    }
    for old in &item.stale {
        lines.push(format!(
            "  ! ignored {} by {}: it named a claim that is no longer current",
            old.op, old.by
        ));
    }
    lines
}
