use std::ffi::OsString;

use beadroll_core::event::{Field, status};
use beadroll_core::id::EventId;
use beadroll_core::json::{Int, Value};
use beadroll_core::op::IntegerField;
use beadroll_core::state::{
    ClaimEnding, EndedClaim, HydratedIssue, Issue, ReleasedOffline, ReopenNote, branch_value,
};
use beadroll_core::text::str_of;
use beadroll_core::view::{CommentView, DependencyView, Detail, Merged, icon};
use beadroll_store::merged_into_default;

use super::conflicts::{AlternativeStyle, alternatives};
use super::line::write_text;
use super::{
    Context, DETAIL_FIELDS, Failure, IssueRef, Line, Lookup, ProjectTarget, Reply, Tone,
    issue_not_found, parse_fields,
};

const HISTORY_SHOWN: usize = 5;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum CommentsView {
    #[default]
    All,
    None,
}

pub(crate) struct ShowArgs {
    pub(crate) ids: Vec<OsString>,
    pub(crate) lookup: Lookup,
    pub(crate) last_comments: Option<Int>,
    pub(crate) comments: CommentsView,
    pub(crate) fields: Vec<OsString>,
}

pub(crate) enum HistoryItem {
    Confirmed(EndedClaim),
    Offline(ReleasedOffline),
}

impl HistoryItem {
    fn sort_key(&self) -> (EventId, EventId) {
        match self {
            HistoryItem::Confirmed(ended) => (ended.ending, ended.claim.id),
            HistoryItem::Offline(released) => (released.ending, released.claim.id),
        }
    }

    fn owner(&self) -> &str {
        match self {
            HistoryItem::Confirmed(ended) => &ended.claim.owner,
            HistoryItem::Offline(released) => &released.claim.owner,
        }
    }

    fn how(&self) -> ClaimEnding {
        match self {
            HistoryItem::Confirmed(ended) => ended.how,
            HistoryItem::Offline(_) => ClaimEnding::Release,
        }
    }

    fn ended_by(&self) -> &str {
        match self {
            HistoryItem::Confirmed(ended) => &ended.ended_by,
            HistoryItem::Offline(released) => &released.ended_by,
        }
    }

    fn ended(&self) -> String {
        match self {
            HistoryItem::Confirmed(ended) => ended.ended(),
            HistoryItem::Offline(released) => released.ended(),
        }
    }

    fn branch(&self) -> Option<String> {
        match self {
            HistoryItem::Confirmed(ended) => ended.claim.branch(),
            HistoryItem::Offline(released) => released.claim.branch(),
        }
    }

    fn reason(&self) -> Option<&str> {
        match self {
            HistoryItem::Confirmed(ended) => ended.reason.as_deref(),
            HistoryItem::Offline(released) => released.reason.as_deref(),
        }
    }

    fn mode_note(&self) -> &'static str {
        match self {
            HistoryItem::Confirmed(_) => "",
            HistoryItem::Offline(_) => ", offline",
        }
    }
}

impl From<HistoryItem> for Value {
    fn from(item: HistoryItem) -> Value {
        match item {
            HistoryItem::Confirmed(ended) => Value::from(ended),
            HistoryItem::Offline(released) => Value::from(released),
        }
    }
}

pub(crate) struct ShownItem {
    pub(crate) detail: Detail,
    pub(crate) claim_history: Vec<HistoryItem>,
    pub(crate) reopen_reason: Option<ReopenNote>,
}

impl ShownItem {
    pub(crate) fn from_hydrated(detail: Detail, issue: HydratedIssue<'_>) -> ShownItem {
        let mut claim_history: Vec<HistoryItem> = issue
            .claim_history()
            .iter()
            .cloned()
            .map(HistoryItem::Confirmed)
            .chain(
                issue
                    .released_offline()
                    .iter()
                    .cloned()
                    .map(HistoryItem::Offline),
            )
            .collect();
        if !issue.released_offline().is_empty() {
            claim_history.sort_by_key(HistoryItem::sort_key);
        }
        ShownItem {
            detail,
            claim_history,
            reopen_reason: issue.reopen_reason().cloned(),
        }
    }

    pub(super) fn render(self, lines: &mut Vec<Line>) -> Value {
        summary(lines, &self.detail);
        handoffs(lines, &self);
        texts(lines, &self.detail);
        dependencies(lines, &self.detail);
        comments(lines, INDENT, &self.detail.comments);
        losses(lines, &self.detail);
        self.into_value()
    }

    pub(crate) fn into_fields(self) -> beadroll_core::json::Fields {
        self.detail
            .into_fields()
            .with_non_empty("claim_history", self.claim_history)
            .with_some("reopen_reason", self.reopen_reason)
    }

    pub(crate) fn into_value(self) -> Value {
        self.into_fields().into_value()
    }
}

pub(crate) fn show(ctx: &Context<'_>, args: &ShowArgs) -> Result<Reply, Failure> {
    let last_comments = args.last_comments.as_ref().map(super::args::usize_or_max);
    let projected = parse_fields(&args.fields, DETAIL_FIELDS)?;
    let targets = args.lookup.parse_all(&args.ids)?;
    let (st, uids) = ctx.select_issues(|st| IssueRef::resolve_uids(&targets, st))?;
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
        trim_comments(&mut detail, args.comments, last_comments);
        if closing[at].is_some()
            && let Some(closed) = &mut detail.closed_on
        {
            closed.merged = Some(match merged.next().flatten() {
                Some(true) => Merged::Yes,
                Some(false) => Merged::No,
                None => Merged::Unknown,
            });
        }
        let shown = ShownItem::from_hydrated(detail, hydrated);
        result.push(shown.render(&mut lines));
    }
    Ok(Reply::new(Value::Array(result), lines)
        .projected(projected, ProjectTarget::Root)
        .answered_from(st))
}

fn trim_comments(detail: &mut Detail, mode: CommentsView, last: Option<usize>) {
    if mode == CommentsView::None {
        detail.comments.clear();
        return;
    }
    let Some(keep) = last else {
        return;
    };
    if detail.comments.len() > keep {
        let drop = detail.comments.len() - keep;
        detail.comments.drain(..drop);
    }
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

fn handoffs(lines: &mut Vec<Line>, shown: &ShownItem) {
    if let Some(note) = &shown.reopen_reason {
        let when = head(&note.at(), 16);
        write_text(
            lines,
            INDENT,
            &format!("reopened by {} ({when}):", note.by),
            &note.reason,
        );
    }
    if shown.claim_history.is_empty() {
        return;
    }
    let total = shown.claim_history.len();
    let skip = total.saturating_sub(HISTORY_SHOWN);
    if skip > 0 {
        lines.push(Line::toned(
            Tone::Dim,
            format!(
                "  ({skip} earlier claim(s) omitted; `bead show {} --json` lists all)",
                shown.detail.id
            ),
        ));
    }
    for ended in shown.claim_history.iter().skip(skip) {
        let when = head(&ended.ended(), 16);
        let branch = ended
            .branch()
            .map_or_else(String::new, |name| format!(" on {name}"));
        let mode = ended.mode_note();
        let header = format!(
            "prior claim: {} ({} by {} at {when}{branch}{mode})",
            ended.owner(),
            ended.how(),
            ended.ended_by()
        );
        match ended.reason() {
            Some(reason) if !reason.is_empty() => {
                write_text(lines, INDENT, &format!("{header}:"), reason);
            }
            _ => lines.push(Line::from(format!("{INDENT}{header}"))),
        }
    }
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

fn summary(lines: &mut Vec<Line>, item: &Detail) {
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
    lines.push(first);
    let mut plain = |text: String| lines.push(Line::from(text));
    if let Some(place) = &item.where_
        && let Some(branch) = branch_value(place)
    {
        let commit = place.get("commit").map(str_of).unwrap_or_default();
        plain(format!(
            "  last worked on branch {} ({})",
            str_of(branch),
            head(&commit, 12)
        ));
    }
    if let Some(closed) = &item.closed_on {
        let merged = match closed.merged {
            Some(Merged::Yes) => " · merged into the default branch",
            Some(Merged::No) => " · NOT yet on the default branch",
            Some(Merged::Unknown) | None => "",
        };
        plain(format!(
            "  closed on {} at {}{merged}",
            or(closed.place.get("branch"), "detached HEAD"),
            head(&or(closed.place.get("commit"), ""), 12)
        ));
    }
    plain(format!(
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
        let branch = held.where_.as_deref().and_then(branch_value);
        plain(format!(
            "  claimed by {} · generation {} · since {}{}",
            held.owner,
            held.generation,
            head(&since, 16),
            branch.map_or_else(String::new, |b| format!(" · on branch {}", str_of(b)))
        ));
    }
    for pending in &item.unconfirmed {
        plain(format!(
            "  {} by {} awaiting the remote's acknowledgement",
            pending.op, pending.by
        ));
    }
    for attempt in &item.provisional_claims {
        plain(format!(
            "  provisional claim by {} since {} (not exclusive)",
            attempt.owner,
            head(&attempt.since(), 16)
        ));
    }
}

fn texts(lines: &mut Vec<Line>, item: &Detail) {
    for field in TEXT_FIELDS {
        let Some(value) = item.field(field).filter(|v| v.truthy()) else {
            continue;
        };
        let name = field.name();
        let value = str_of(value);
        if matches!(field, Field::ExternalRef | Field::EstimatedMinutes) {
            lines.push(Line::from(format!("{INDENT}{name}: {value}")));
        } else {
            write_text(lines, INDENT, &format!("{name}:"), &value);
        }
    }
    if !item.labels.is_empty() {
        lines.push(Line::from(format!("  labels: {}", item.labels.join(", "))));
    }
}

fn dependencies(lines: &mut Vec<Line>, item: &Detail) {
    let resolved = |label: &str, dep: &DependencyView| {
        Line::from(format!(
            "  {label} ({}): {} [{}] {}",
            dep.dependency_type,
            dep.id,
            str_of(&dep.status),
            str_of(&dep.title)
        ))
    };
    for dep in &item.dependencies {
        lines.push(resolved("depends on", dep));
    }
    for dep in &item.unresolved_dependencies {
        lines.push(Line::from(format!(
            "  depends on ({}): {} (not an issue yet)",
            dep.dependency_type, dep.id
        )));
    }
    for dep in &item.dependents {
        lines.push(resolved("needed by", dep));
    }
}

pub(super) fn comments(lines: &mut Vec<Line>, indent: &str, comments: &[CommentView]) {
    for comment in comments {
        let said = format!(
            "[{}] {}:",
            head(&or(Some(&comment.created_at), "?"), 16),
            or(Some(&comment.author), "?")
        );
        write_text(lines, indent, &said, &str_of(&comment.text));
    }
}

fn losses(lines: &mut Vec<Line>, item: &Detail) {
    for (field, options) in &item.conflicts {
        let shown = alternatives(options, AlternativeStyle::Inline);
        lines.push(Line::from(format!(
            "  ⚠ {} was changed on two machines at once: {shown}",
            field.name()
        )));
    }
    for lost in &item.lost_claims {
        lines.push(Line::from(format!(
            "  ! claim by {} lost to {}",
            lost.by, lost.held_by
        )));
    }
    for old in &item.stale {
        lines.push(Line::from(format!(
            "  ! ignored {} by {}: it named a claim that is no longer current",
            old.op, old.by
        )));
    }
}
