use std::collections::BTreeSet;
use std::ffi::OsString;

use beadroll_core::event::{DONE, Field};
use beadroll_core::id::EventId;
use beadroll_core::json::{Fields, Value};
use beadroll_core::state::Issue;
use beadroll_core::text::str_of;
use beadroll_core::view::Brief;
use beadroll_store::{view, view_outline};

use super::list::{FilterArgs, build_filters};
use super::select::{Filters, matching};
use super::statuses::filterable;
use super::{
    Context, Failure, Line, Lookup, Outcome, SearchScope, Tone, first, need_tracker, parse_fields,
    row, say_not_shown,
};

const MAX_SNIPPETS: usize = 3;
const SNIPPET_RADIUS: usize = 50;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum BlockedView {
    #[default]
    Issues,
    Bottlenecks,
}

pub(crate) struct BlockedArgs {
    pub(crate) root: Option<OsString>,
    pub(crate) view: BlockedView,
    pub(crate) lookup: Lookup,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum SnippetMode {
    #[default]
    Hide,
    Show,
}

pub(crate) struct SearchArgs {
    pub(crate) query: OsString,
    pub(crate) scope: SearchScope,
    pub(crate) status: Vec<OsString>,
    pub(crate) filters: FilterArgs,
    pub(crate) epic: Option<OsString>,
    pub(crate) parent: Option<OsString>,
    pub(crate) snippets: SnippetMode,
    pub(crate) lookup: Lookup,
}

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

struct BottleneckItem {
    brief: Brief,
    effective_priority: Value,
    blocks_count: usize,
    blocked_ids: Vec<String>,
}

impl From<BottleneckItem> for Value {
    fn from(item: BottleneckItem) -> Value {
        item.brief
            .into_fields()
            .with("effective_priority", item.effective_priority)
            .with("blocks_count", item.blocks_count as i64)
            .with("blocked_ids", item.blocked_ids)
            .into_value()
    }
}

pub(crate) fn blocked(ctx: &Context<'_>, args: &BlockedArgs) -> Result<Outcome, Failure> {
    let root = args.lookup.parse_optional(args.root.as_deref())?;
    let st = view_outline(ctx.ws)?;
    need_tracker(&st)?;
    let scope: Option<BTreeSet<EventId>> = match root {
        Some(target) => {
            let uid = target.resolve(&st)?.uid();
            let mut set = st.descendants(uid);
            set.insert(uid);
            Some(set)
        }
        None => None,
    };
    if args.view == BlockedView::Bottlenecks {
        return Ok(bottlenecks(st, scope.as_ref()));
    }
    let lists = st.blocker_lists();
    let mut items: Vec<(&Issue, Vec<&Issue>)> = (st.issues())
        .filter(|i| !st.is_done(i))
        .filter(|i| {
            scope
                .as_ref()
                .is_none_or(|allowed| allowed.contains(&i.uid()))
        })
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

fn bottlenecks(st: beadroll_core::state::State, scope: Option<&BTreeSet<EventId>>) -> Outcome {
    let (result, lines) = {
        let leverage = st.leverage();
        let found = leverage.bottlenecks(scope);
        let mut result = Vec::with_capacity(found.len());
        let mut lines = Vec::with_capacity(found.len());
        for entry in found {
            let blocked_ids: Vec<String> =
                entry.blocked.iter().map(|i| i.key().to_owned()).collect();
            let count = blocked_ids.len();
            let shown: Vec<&str> = blocked_ids.iter().take(5).map(String::as_str).collect();
            let suffix = if count > 5 {
                format!(", +{}", count - 5)
            } else {
                String::new()
            };
            lines.push(
                row(&st, entry.blocker)
                    .with(Tone::Plain, format!("  ⟶ blocks {count}: "))
                    .with(Tone::Id, format!("{}{suffix}", shown.join(", "))),
            );
            result.push(Value::from(BottleneckItem {
                brief: st.brief(entry.blocker),
                effective_priority: leverage.effective_priority(entry.blocker).to_value(),
                blocks_count: count,
                blocked_ids,
            }));
        }
        if lines.is_empty() {
            lines.push("No bottlenecks".into());
        }
        (result, lines)
    };
    Outcome::new(Value::Array(result), lines).answered_from(st)
}

struct MatchSnippet {
    field: String,
    snippet: String,
}

impl From<MatchSnippet> for Value {
    fn from(m: MatchSnippet) -> Value {
        Fields::new()
            .with("field", m.field)
            .with("snippet", m.snippet)
            .into_value()
    }
}

struct SearchHit {
    brief: Brief,
    matches: Vec<MatchSnippet>,
}

impl From<SearchHit> for Value {
    fn from(hit: SearchHit) -> Value {
        hit.brief
            .into_fields()
            .with_non_empty("matches", hit.matches)
            .into_value()
    }
}

pub(crate) fn search(ctx: &Context<'_>, args: &SearchArgs) -> Result<Outcome, Failure> {
    let projected = parse_fields(&args.filters.fields)?;
    let epic = args.lookup.parse_optional(args.epic.as_deref())?;
    let parent = args.lookup.parse_optional(args.parent.as_deref())?;
    let filters = Filters {
        all: args.scope == SearchScope::All,
        deferred: true,
        parent,
        ..build_filters(&args.status, &args.filters, None, &[], args.lookup)?
    };
    let st = view(ctx.ws)?;
    need_tracker(&st)?;
    filterable(&st, &filters.status)?;
    let beneath = match &epic {
        Some(root) => Some(st.descendants(root.resolve(&st)?.uid())),
        None => None,
    };
    let candidates: Vec<&Issue> = matching(&st, &filters)?
        .into_iter()
        .filter(|issue| {
            beneath
                .as_ref()
                .is_none_or(|set| set.contains(&issue.uid()))
        })
        .collect();
    let needle = args.query.to_str().map(str::to_lowercase);
    let mut hits: Vec<(&Issue, Vec<MatchSnippet>)> = Vec::new();
    for issue in candidates {
        if args.status.is_empty()
            && args.scope == SearchScope::Open
            && DONE.contains(&issue.status())
        {
            continue;
        }
        let Some(needle) = &needle else {
            continue;
        };
        let matches = collect_matches(issue, needle)?;
        if !matches.is_empty() {
            hits.push((issue, matches));
        }
    }
    hits.sort_by(|(a, _), (b, _)| {
        a.priority()
            .cmp(&b.priority())
            .then_with(|| a.key().cmp(b.key()))
    });
    let (hits, left_out) = first(hits, &args.filters.limit);
    let mut lines: Vec<Line> = Vec::new();
    let mut items: Vec<Value> = Vec::with_capacity(hits.len());
    for (issue, matches) in hits {
        lines.push(row(&st, issue));
        if args.snippets == SnippetMode::Show {
            for m in &matches {
                lines.push(Line::toned(
                    Tone::Dim,
                    format!("  ↳ {}: {}", m.field, m.snippet),
                ));
            }
        }
        items.push(Value::from(SearchHit {
            brief: st.brief(issue),
            matches,
        }));
    }
    if lines.is_empty() {
        lines.push("No matches".into());
    }
    say_not_shown(&mut lines, items.len(), left_out, "match", "matches");
    Ok(Outcome::new(Value::Array(items), lines)
        .projected(projected)
        .answered_from(st))
}

fn collect_matches(issue: &Issue, needle: &str) -> Result<Vec<MatchSnippet>, Failure> {
    let hydrated = issue.hydrated()?;
    let mut matches = Vec::new();
    let mut check = |field: String, text: &str| {
        if matches.len() >= MAX_SNIPPETS {
            return;
        }
        if let Some(snippet) = snippet_around(text, needle) {
            matches.push(MatchSnippet { field, snippet });
        }
    };
    check("id".to_owned(), issue.key());
    check("title".to_owned(), issue.title());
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
        if !text.is_empty() {
            check(field.name().to_owned(), &text);
        }
    }
    for (index, comment) in hydrated.comments().iter().enumerate() {
        let text = comment.get("text").map(|t| str_of(&t)).unwrap_or_default();
        if !text.is_empty() {
            check(format!("comment[{index}]"), &text);
        }
    }
    Ok(matches)
}

fn snippet_around(text: &str, needle_lower: &str) -> Option<String> {
    if needle_lower.is_empty() {
        return Some(collapse_snippet(text, 0, SNIPPET_RADIUS * 2));
    }
    let (start_char, end_char, total_chars) = if text.is_ascii() {
        let lower = text.to_ascii_lowercase();
        let byte_pos = lower.find(needle_lower)?;
        (byte_pos, byte_pos + needle_lower.len(), text.len())
    } else {
        let mut lower = String::with_capacity(text.len());
        let mut src_char_for_byte: Vec<usize> = Vec::with_capacity(text.len());
        let mut count = 0usize;
        for (char_idx, ch) in text.chars().enumerate() {
            count = char_idx + 1;
            for lc in ch.to_lowercase() {
                lower.push(lc);
                src_char_for_byte.resize(lower.len(), char_idx);
            }
        }
        let byte_pos = lower.find(needle_lower)?;
        let end_byte = byte_pos + needle_lower.len();
        let start_char = src_char_for_byte.get(byte_pos).copied().unwrap_or(0);
        let end_char = src_char_for_byte
            .get(end_byte.saturating_sub(1))
            .copied()
            .map_or(count, |idx| idx + 1);
        (start_char, end_char, count)
    };
    let start = start_char.saturating_sub(SNIPPET_RADIUS);
    let end = (end_char + SNIPPET_RADIUS).min(total_chars);
    let mut body = collapse_snippet(text, start, end);
    if start > 0 {
        body.insert_str(0, "...");
    }
    if end < total_chars {
        body.push_str("...");
    }
    Some(body)
}

fn collapse_snippet(text: &str, start: usize, end: usize) -> String {
    let slice: String = text
        .chars()
        .skip(start)
        .take(end.saturating_sub(start))
        .collect();
    slice.split_whitespace().collect::<Vec<_>>().join(" ")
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
