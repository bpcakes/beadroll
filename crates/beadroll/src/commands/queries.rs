use std::ffi::{OsStr, OsString};

use beadroll_core::event::{DONE, Field};
use beadroll_core::json::{Fields, Value};
use beadroll_core::state::Issue;
use beadroll_core::text::str_of;
use beadroll_core::view::Brief;
use beadroll_store::{view, view_outline};

use super::{
    BRIEF_FIELDS, Context, Failure, Line, Outcome, ProjectTarget, Tone, listed, need_tracker,
    parse_fields, row,
};
use crate::commands::SearchScope;

struct BlockedIssue {
    brief: Brief,
    blocked_by: Vec<String>,
}

impl From<BlockedIssue> for Value {
    fn from(item: BlockedIssue) -> Value {
        item.brief
            .into_fields()
            .with("blocked_by", item.blocked_by)
            .into_value()
    }
}

pub(crate) fn blocked(ctx: &Context<'_>) -> Result<Outcome, Failure> {
    let st = view_outline(ctx.ws)?;
    need_tracker(&st)?;
    let lists = st.blocker_lists();
    let mut items: Vec<(&Issue, Vec<&Issue>)> = (st.issues())
        .filter(|i| !st.is_done(i))
        .map(|i| (i, lists.of(i)))
        .filter(|(_, blockers)| !blockers.is_empty())
        .collect();
    items.sort_by(|(a, _), (b, _)| a.key().cmp(b.key()));
    let mut result = Vec::with_capacity(items.len());
    let mut lines: Vec<Line> = Vec::with_capacity(items.len());
    for (issue, blockers) in items {
        let blockers: Vec<String> = blockers.iter().map(|b| b.key().to_owned()).collect();
        lines.push(
            row(&st, issue)
                .with(Tone::Plain, "  ⟵ ")
                .with(Tone::Id, blockers.join(", ")),
        );
        result.push(Value::from(BlockedIssue {
            brief: st.brief(issue),
            blocked_by: blockers,
        }));
    }
    if lines.is_empty() {
        lines.push("Nothing is blocked".into());
    }
    Ok(Outcome::new(Value::Array(result), lines).answered_from(st))
}

pub(crate) fn search(
    ctx: &Context<'_>,
    query: &OsStr,
    scope: SearchScope,
    fields: &[OsString],
) -> Result<Outcome, Failure> {
    let projected = parse_fields(fields, BRIEF_FIELDS)?;
    let st = view(ctx.ws)?;
    need_tracker(&st)?;
    let needle = query.to_str().map(str::to_lowercase);
    let mut hits: Vec<&Issue> = Vec::new();
    for issue in st.issues() {
        if DONE.contains(&issue.status()) && scope == SearchScope::Open {
            continue;
        }
        let Some(needle) = &needle else {
            continue;
        };
        let hydrated = issue.hydrated()?;
        let mut haystack: Vec<String> = vec![issue.key().to_owned(), issue.title().to_owned()];
        for field in [
            Field::Description,
            Field::AcceptanceCriteria,
            Field::Notes,
            Field::Design,
            Field::ExternalRef,
        ] {
            let text = hydrated
                .get(field)
                .filter(|v| v.truthy())
                .map(str_of)
                .unwrap_or_default();
            haystack.push(text);
        }
        for comment in hydrated.comments() {
            haystack.push(comment.get("text").map(|t| str_of(&t)).unwrap_or_default());
        }
        if haystack
            .iter()
            .any(|text| text.to_lowercase().contains(needle.as_str()))
        {
            hits.push(issue);
        }
    }
    hits.sort_by(|a, b| {
        a.priority()
            .cmp(&b.priority())
            .then_with(|| a.key().cmp(b.key()))
    });
    let listed = listed(&st, &hits, "No matches");
    Ok(Outcome::new(listed.issues, listed.lines)
        .projected(projected, ProjectTarget::Root)
        .answered_from(st))
}

struct LintFinding {
    id: String,
    title: Value,
    problem: &'static str,
}

impl From<LintFinding> for Value {
    fn from(finding: LintFinding) -> Value {
        Fields::new()
            .with("id", finding.id)
            .with("title", finding.title)
            .with("problem", finding.problem)
            .into_value()
    }
}

struct LintResult {
    findings: Vec<LintFinding>,
}

impl From<LintResult> for Value {
    fn from(result: LintResult) -> Value {
        let count = result.findings.len() as i64;
        Fields::new()
            .with("findings", result.findings)
            .with("count", count)
            .into_value()
    }
}

pub(crate) fn lint(ctx: &Context<'_>) -> Result<Outcome, Failure> {
    let st = view(ctx.ws)?;
    need_tracker(&st)?;
    let mut missing = Vec::new();
    for issue in st.issues() {
        if DONE.contains(&issue.status())
            || !matches!(issue.issue_type(), "task" | "bug" | "feature")
        {
            continue;
        }
        let issue = issue.hydrated()?;
        if !issue
            .get(Field::AcceptanceCriteria)
            .is_some_and(Value::truthy)
        {
            missing.push(issue);
        }
    }
    missing.sort_by(|a, b| a.key().cmp(b.key()));
    let problem = "missing acceptance criteria";
    let findings: Vec<LintFinding> = missing
        .iter()
        .map(|issue| LintFinding {
            id: issue.key().to_owned(),
            title: issue.get(Field::Title).cloned().unwrap_or(Value::Null),
            problem,
        })
        .collect();
    let mut lines: Vec<String> = findings
        .iter()
        .map(|finding| format!("{}: {}", finding.id, finding.problem))
        .collect();
    if lines.is_empty() {
        lines.push("Clean".to_owned());
    }
    Ok(Outcome::new(LintResult { findings }, lines).answered_from(st))
}
