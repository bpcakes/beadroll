mod lint;
mod snippets;

use std::collections::BTreeSet;
use std::ffi::OsString;

pub(crate) use self::lint::lint;
use self::snippets::{MatchSnippet, collect_matches, has_match};

use beadroll_core::event::DONE;
use beadroll_core::id::EventId;
use beadroll_core::json::Value;
use beadroll_core::state::Issue;
use beadroll_core::view::Brief;
use beadroll_store::{view_outline, view_selecting};

use super::list::{FilterArgs, build_filters};
use super::select::{Filters, matching};
use super::statuses::filterable;
use super::{
    Context, Failure, Line, Lookup, Outcome, OutputMode, ProjectTarget, SEARCH_FIELDS, SearchScope,
    Tone, first, need_tracker, parse_fields, row, say_not_shown,
};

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
            Some(st.subtree(uid, beadroll_core::query::Subtree::IncludingRoot))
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
        let readiness = st.readiness();
        let found = st.bottlenecks(&readiness, scope);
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
                effective_priority: Value::from(entry.effective_priority.number()),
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
    let projected = parse_fields(&args.filters.fields, SEARCH_FIELDS)?;
    let epic = args.lookup.parse_optional(args.epic.as_deref())?;
    let parent = args.lookup.parse_optional(args.parent.as_deref())?;
    let filters = Filters {
        all: args.scope == SearchScope::All,
        deferred: true,
        parent,
        ..build_filters(&args.status, &args.filters, None, &[], args.lookup)?
    };
    let needle = args.query.to_str().map(str::to_lowercase);
    let (st, candidate_uids) = view_selecting(ctx.ws, |st| {
        need_tracker(st)?;
        filterable(st, &filters.status)?;
        let beneath = match &epic {
            Some(root) => Some(st.subtree(
                root.resolve(st)?.uid(),
                beadroll_core::query::Subtree::IncludingRoot,
            )),
            None => None,
        };
        let candidate_uids: Vec<EventId> = matching(st, &filters)?
            .into_iter()
            .filter(|issue| {
                beneath
                    .as_ref()
                    .is_none_or(|set| set.contains(&issue.uid()))
                    && !(args.status.is_empty()
                        && args.scope == SearchScope::Open
                        && DONE.contains(&issue.status()))
            })
            .map(Issue::uid)
            .collect();
        let hydrate = if needle.is_some() {
            candidate_uids.clone()
        } else {
            Vec::new()
        };
        Ok::<_, Failure>((candidate_uids, hydrate))
    })?;
    let mut hits: Vec<&Issue> = Vec::new();
    if let Some(needle) = &needle {
        for uid in candidate_uids {
            let Some(issue) = st.issue(uid) else {
                continue;
            };
            if has_match(issue, needle)? {
                hits.push(issue);
            }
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
        .projected(projected, ProjectTarget::Root)
        .answered_from(st))
}
