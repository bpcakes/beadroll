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
    Context, Failure, Line, Lookup, Outcome, OutputMode, SearchScope, Tone, first, need_tracker,
    parse_fields, row, say_not_shown,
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
    let candidates: Vec<&Issue> = match &scope {
        Some(allowed) => allowed
            .iter()
            .filter_map(|uid| st.issue(*uid))
            .filter(|i| !st.is_done(i))
            .collect(),
        None => st.issues().filter(|i| !st.is_done(i)).collect(),
    };
    let lists = if scope.is_some() {
        st.blocker_lists_for(&candidates)
    } else {
        st.blocker_lists()
    };
    let mut items: Vec<(&Issue, Vec<&Issue>)> = candidates
        .into_iter()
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
    let mut hits: Vec<&Issue> = Vec::new();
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
        if has_match(issue, needle)? {
            hits.push(issue);
        }
    }
    hits.sort_by(|a, b| {
        a.priority()
            .cmp(&b.priority())
            .then_with(|| a.key().cmp(b.key()))
    });
    let (hits, left_out) = first(hits, &args.filters.limit);
    let want_snippets = ctx.output == OutputMode::Json || args.snippets == SnippetMode::Show;
    let mut lines: Vec<Line> = Vec::new();
    let mut items: Vec<Value> = Vec::with_capacity(hits.len());
    for issue in hits {
        let matches = match (want_snippets, &needle) {
            (true, Some(needle)) => collect_matches(issue, needle)?,
            _ => Vec::new(),
        };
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

const SEARCH_FIELDS: [Field; 5] = [
    Field::Description,
    Field::AcceptanceCriteria,
    Field::Notes,
    Field::Design,
    Field::ExternalRef,
];

fn text_matches(text: &str, needle_lower: &str) -> bool {
    if needle_lower.is_empty() {
        return true;
    }
    if text.is_ascii() {
        text.to_ascii_lowercase().contains(needle_lower)
    } else {
        text.to_lowercase().contains(needle_lower)
    }
}

fn has_match(issue: &Issue, needle: &str) -> Result<bool, Failure> {
    let hydrated = issue.hydrated()?;
    if text_matches(issue.key(), needle) || text_matches(issue.title(), needle) {
        return Ok(true);
    }
    for field in SEARCH_FIELDS {
        let text = hydrated
            .get(field)
            .filter(|v| v.truthy())
            .map(str_of)
            .unwrap_or_default();
        if !text.is_empty() && text_matches(&text, needle) {
            return Ok(true);
        }
    }
    for comment in hydrated.comments() {
        let text = comment.get("text").map(|t| str_of(&t)).unwrap_or_default();
        if !text.is_empty() && text_matches(&text, needle) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn push_snippet(matches: &mut Vec<MatchSnippet>, field: String, text: &str, needle: &str) {
    if matches.len() < MAX_SNIPPETS
        && let Some(snippet) = snippet_around(text, needle)
    {
        matches.push(MatchSnippet { field, snippet });
    }
}

fn collect_matches(issue: &Issue, needle: &str) -> Result<Vec<MatchSnippet>, Failure> {
    let hydrated = issue.hydrated()?;
    let mut matches = Vec::new();
    push_snippet(&mut matches, "id".to_owned(), issue.key(), needle);
    push_snippet(&mut matches, "title".to_owned(), issue.title(), needle);
    for field in SEARCH_FIELDS {
        if matches.len() >= MAX_SNIPPETS {
            break;
        }
        let text = hydrated
            .get(field)
            .filter(|v| v.truthy())
            .map(str_of)
            .unwrap_or_default();
        if !text.is_empty() {
            push_snippet(&mut matches, field.name().to_owned(), &text, needle);
        }
    }
    for (index, comment) in hydrated.comments().iter().enumerate() {
        if matches.len() >= MAX_SNIPPETS {
            break;
        }
        let text = comment.get("text").map(|t| str_of(&t)).unwrap_or_default();
        if !text.is_empty() {
            push_snippet(&mut matches, format!("comment[{index}]"), &text, needle);
        }
    }
    Ok(matches)
}

fn match_range_in_source(text: &str, needle_lower: &str) -> Option<(usize, usize, usize)> {
    if text.is_ascii() {
        let lower = text.to_ascii_lowercase();
        let byte_pos = lower.find(needle_lower)?;
        return Some((byte_pos, byte_pos + needle_lower.len(), text.len()));
    }
    let lower = text.to_lowercase();
    let byte_pos = lower.find(needle_lower)?;
    let lower_start = lower[..byte_pos].chars().count();
    let lower_end = lower_start + needle_lower.chars().count();
    let mut start_char = None;
    let mut end_char = None;
    let mut lower_pos = 0usize;
    let mut total_chars = 0usize;
    for (idx, ch) in text.chars().enumerate() {
        total_chars = idx + 1;
        let next_pos = lower_pos + ch.to_lowercase().count();
        if start_char.is_none() && next_pos > lower_start {
            start_char = Some(idx);
        }
        if end_char.is_none() && next_pos >= lower_end {
            end_char = Some(idx + 1);
        }
        lower_pos = next_pos;
    }
    Some((
        start_char.unwrap_or(0),
        end_char.unwrap_or(total_chars),
        total_chars,
    ))
}

fn snippet_around(text: &str, needle_lower: &str) -> Option<String> {
    if needle_lower.is_empty() {
        return Some(collapse_snippet(text, 0, SNIPPET_RADIUS * 2));
    }
    let (start_char, end_char, total_chars) = match_range_in_source(text, needle_lower)?;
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
