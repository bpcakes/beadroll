//! `bead show`: issues in full, and how a human reads them.

use std::ffi::OsString;

use beadroll_core::event::status;
use beadroll_core::json::{self, Format, Object, Value};
use beadroll_core::op::IntegerField;
use beadroll_core::state::Issue;
use beadroll_core::text::str_of;
use beadroll_core::view::icon;
use beadroll_store::merged_into_default;

use super::{Context, Failure, Line, Outcome, Tone, need_tracker, resolve_arg, view_of, written};

/// The issues `ids` name in full, each with whether the commit that closed it is on the default
/// branch.
pub(crate) fn show(ctx: &Context<'_>, ids: &[OsString]) -> Result<Outcome, Failure> {
    let st = view_of(ctx.ws, ids)?;
    need_tracker(&st)?;
    // Every key is resolved first, so that what their details share (the issues that depend on
    // them, roll-lqjj.20, and readiness, roll-lqjj.24) is found once for all of them; a key that
    // names no issue still fails where it stands, after the issues before it.
    let issues: Vec<_> = ids.iter().map(|key| resolve_arg(&st, key)).collect();
    let details = st.details_of(
        issues
            .iter()
            .filter_map(|issue| issue.as_ref().ok())
            .copied(),
    );
    // Whether each closing commit is on the default branch is asked of git once for all of them
    // (roll-lqjj.26): the commits of the issues before the first key that names none, where the
    // command stops.
    let closing: Vec<Option<String>> = (issues.iter())
        .map_while(|issue| issue.as_ref().ok())
        .map(|issue| closing_commit(issue))
        .collect();
    let asked: Vec<&str> = closing.iter().flatten().map(String::as_str).collect();
    let mut merged = merged_into_default(&ctx.ws.settings, &asked)?.into_iter();
    let mut result = Vec::new();
    for (at, issue) in issues.into_iter().enumerate() {
        let issue = issue?;
        let mut detail = details.of(issue.hydrated()?);
        if closing[at].is_some()
            && let Some(at) = detail.get_index_of("closed_on")
        {
            let merged = match merged.next().flatten() {
                Some(merged) => Value::Bool(merged),
                None => Value::from("unknown"),
            };
            detail.shift_insert(at + 1, "merged".into(), merged);
        }
        result.push(detail);
    }
    let lines: Vec<Line> = result.iter().flat_map(lines_of).collect();
    let result = Value::from(result);
    Ok(Outcome::new(result, lines).answered_from(st))
}

/// The commit a closed issue's detail shows under `closed_on`, empty when it names none; `None` for
/// an issue that is not closed or shows no `closed_on`.
fn closing_commit(issue: &Issue) -> Option<String> {
    let place = issue.closed_on().filter(|place| place.truthy())?;
    let commit = (place.get("commit"))
        .filter(|commit| commit.truthy())
        .map(str_of);
    (issue.status() == status::CLOSED).then(|| commit.unwrap_or_default())
}

/// The member `key` rendered as text, or an empty string when absent.
fn field(item: &Object, key: &str) -> String {
    item.get(key).map(str_of).unwrap_or_default()
}

/// The member `key` of an object value.
fn member<'v>(value: Option<&'v Value>, key: &str) -> Option<&'v Value> {
    value.and_then(|v| v.get(key))
}

/// The first `n` Unicode scalar values of `text`.
fn head(text: &str, n: usize) -> String {
    text.chars().take(n).collect()
}

/// The value as text, substituting `default` when it is falsy.
fn or(value: Option<&Value>, default: &str) -> String {
    value
        .filter(|v| v.truthy())
        .map_or_else(|| default.to_owned(), str_of)
}

/// An issue's lines, as `show` prints it for a human.
pub(super) fn lines_of(item: &Object) -> Vec<Line> {
    let (first, rest) = summary(item);
    let mut lines = vec![first];
    lines.extend(rest.into_iter().map(Line::from));
    lines.extend(texts(item));
    lines.extend(dependencies(item).into_iter().map(Line::from));
    lines.extend(comments(item));
    lines.extend(losses(item).into_iter().map(Line::from));
    lines
}

/// What starts each line of an issue after its first.
const INDENT: &str = "  ";

/// The fields that are texts someone wrote for a reader: a line break in one is a line break when
/// it is shown ([`written`]). Every other value is one line, whatever it holds.
const WRITTEN: [&str; 5] = [
    "description",
    "acceptance_criteria",
    "notes",
    "design",
    "close_reason",
];

/// The issue's first lines: what it is, where it was worked on and closed, and who holds it.
fn summary(item: &Object) -> (Line, Vec<String>) {
    let mut lines = Vec::new();
    let status = field(item, "status");
    let priority = item
        .get("priority")
        .and_then(IntegerField::read)
        .map_or_else(String::new, |priority| priority.to_string());
    let first = Line::new()
        .with(Tone::of_status(&status), icon(&status))
        .with(Tone::Plain, " ")
        .with(Tone::Id, field(item, "id"))
        .with(Tone::Plain, " · ")
        .with(Tone::Strong, field(item, "title"))
        .with(Tone::Plain, "   [")
        .with(Tone::of_priority(&priority), format!("P{priority}"))
        .with(Tone::Plain, " · ")
        .with(Tone::of_status(&status), status.to_uppercase())
        .with(Tone::Plain, "]");
    let place = item.get("where");
    if let Some(branch) = member(place, "branch").filter(|b| b.truthy()) {
        let commit = member(place, "commit").map(str_of).unwrap_or_default();
        lines.push(format!(
            "  last worked on branch {} ({})",
            str_of(branch),
            head(&commit, 12)
        ));
    }
    if let Some(closed) = item.get("closed_on").filter(|c| c.truthy()) {
        let merged = match item.get("merged") {
            Some(Value::Bool(true)) => " · merged into the default branch",
            Some(Value::Bool(false)) => " · NOT yet on the default branch",
            _ => "",
        };
        lines.push(format!(
            "  closed on {} at {}{merged}",
            or(closed.get("branch"), "detached HEAD"),
            head(&or(closed.get("commit"), ""), 12)
        ));
    }
    lines.push(format!(
        "  type {} · created {} by {}{}",
        field(item, "issue_type"),
        head(&field(item, "created_at"), 10),
        or(item.get("created_by"), "unknown"),
        match item.get("assignee").filter(|a| a.truthy()) {
            Some(assignee) => format!(" · assignee {}", str_of(assignee)),
            None => String::new(),
        }
    ));
    if let Some(held) = item.get("claim").filter(|c| c.truthy()) {
        let since = member(Some(held), "since").map(str_of).unwrap_or_default();
        let branch = member(member(Some(held), "where"), "branch").filter(|b| b.truthy());
        lines.push(format!(
            "  claimed by {} · generation {} · since {}{}",
            member(Some(held), "owner").map(str_of).unwrap_or_default(),
            member(Some(held), "generation")
                .map(str_of)
                .unwrap_or_default(),
            head(&since, 16),
            branch.map_or_else(String::new, |b| format!(" · on branch {}", str_of(b)))
        ));
    }
    for pending in list(item, "unconfirmed") {
        lines.push(format!(
            "  {} by {} awaiting the remote's acknowledgement",
            text_of(pending, "op"),
            text_of(pending, "by")
        ));
    }
    for attempt in list(item, "provisional_claims") {
        lines.push(format!(
            "  provisional claim by {} since {} (not exclusive)",
            text_of(attempt, "owner"),
            head(&text_of(attempt, "since"), 16)
        ));
    }
    (first, lines)
}

/// The issue's texts and other fields, each under its name, and its labels.
fn texts(item: &Object) -> Vec<Line> {
    let mut lines = Vec::new();
    for name in [
        "description",
        "acceptance_criteria",
        "notes",
        "design",
        "external_ref",
        "estimated_minutes",
        "close_reason",
    ] {
        let Some(value) = item.get(name).filter(|v| v.truthy()) else {
            continue;
        };
        let value = str_of(value);
        if WRITTEN.contains(&name) {
            lines.extend(written(INDENT, &format!("{name}:"), &value));
        } else {
            lines.push(Line::from(format!("{INDENT}{name}: {value}")));
        }
    }
    if let Some(Value::Array(labels)) = item.get("labels").filter(|l| l.truthy()) {
        let labels: Vec<String> = labels.iter().map(str_of).collect();
        lines.push(Line::from(format!("  labels: {}", labels.join(", "))));
    }
    lines
}

/// The issue's dependencies, both ways.
fn dependencies(item: &Object) -> Vec<String> {
    let mut lines = Vec::new();
    for dep in list(item, "dependencies") {
        lines.push(format!(
            "  depends on ({}): {} [{}] {}",
            text_of(dep, "dependency_type"),
            text_of(dep, "id"),
            text_of(dep, "status"),
            text_of(dep, "title")
        ));
    }
    for dep in list(item, "unresolved_dependencies") {
        lines.push(format!(
            "  depends on ({}): {} (not an issue yet)",
            text_of(dep, "dependency_type"),
            text_of(dep, "id")
        ));
    }
    for dep in list(item, "dependents") {
        lines.push(format!(
            "  needed by ({}): {} [{}] {}",
            text_of(dep, "dependency_type"),
            text_of(dep, "id"),
            text_of(dep, "status"),
            text_of(dep, "title")
        ));
    }
    lines
}

/// The issue's comments: when each was made and by whom, and what it says.
fn comments(item: &Object) -> Vec<Line> {
    let mut lines = Vec::new();
    for comment in list(item, "comments") {
        let said = format!(
            "[{}] {}:",
            head(&or(comment.get("created_at"), "?"), 16),
            or(comment.get("author"), "?")
        );
        lines.extend(written(INDENT, &said, &text_of(comment, "text")));
    }
    lines
}

/// The issue's conflicts, and the claims and ends that lost.
fn losses(item: &Object) -> Vec<String> {
    let mut lines = Vec::new();
    if let Some(Value::Object(conflicts)) = item.get("conflicts") {
        for (name, options) in conflicts.iter() {
            let options: Vec<String> = options
                .as_array()
                .unwrap_or_default()
                .iter()
                .map(|o| {
                    // each value as JSON
                    let value = o.get("value").unwrap_or(&Value::Null);
                    let shown = json::write(value, Format::COMPACT)
                        .unwrap_or_else(|_| format!("{value:?}"));
                    // a close's reason, which is what two closes are told apart by
                    let reason = match o.get("close_reason") {
                        Some(reason) => format!(" ({})", str_of(reason)),
                        None => String::new(),
                    };
                    format!("{shown}{reason} by {}", text_of(o, "by"))
                })
                .collect();
            lines.push(format!(
                "  ⚠ {name} was changed on two machines at once: {}",
                options.join(" | ")
            ));
        }
    }
    for lost in list(item, "lost_claims") {
        lines.push(format!(
            "  ! claim by {} lost to {}",
            text_of(lost, "by"),
            text_of(lost, "held_by")
        ));
    }
    for old in list(item, "stale") {
        lines.push(format!(
            "  ! ignored {} by {}: it named a claim that is no longer current",
            text_of(old, "op"),
            text_of(old, "by")
        ));
    }
    lines
}

/// The items of the list member `key`, none when it is not there.
fn list<'i>(item: &'i Object, key: &str) -> &'i [Value] {
    item.get(key).and_then(Value::as_array).unwrap_or_default()
}

/// A member of a value rendered as text, or the empty string when absent.
fn text_of(value: &Value, key: &str) -> String {
    value.get(key).map(str_of).unwrap_or_default()
}
