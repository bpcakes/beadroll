use std::collections::{BTreeSet, HashMap, HashSet};
use std::ffi::OsString;

use beadroll_core::code::Code;
use beadroll_core::event::status;
use beadroll_core::id::EventId;
use beadroll_core::json::{Fields, Int, Value};
use beadroll_core::query::{IssueLeverage, Readiness, SortOrder};
use beadroll_core::state::{Issue, State};
use beadroll_store::{Label, replica_id, view_outline};

use super::args::TextValidity;
use super::select::{ClaimFilter, IdFilter, matching, nothing_ready, slice_window};
use super::statuses::filterable;
use super::{
    Context, Failure, Filters, IssueRef, Line, Lookup, Outcome, OutputMode, Tone, first, listed,
    need_tracker, parse_fields, parse_sort, parse_uid_arg, project_value, row, say_not_shown,
    split_args, split_comma_operands,
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum UncontestedMode {
    #[default]
    All,
    Uncontested,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum ClaimScope {
    #[default]
    Any,
    Mine,
    Unclaimed,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum ConflictedMode {
    #[default]
    Any,
    Only,
}

pub(crate) struct FilterArgs {
    pub(crate) issue_type: Vec<OsString>,
    pub(crate) label: Vec<OsString>,
    pub(crate) exclude_label: Vec<OsString>,
    pub(crate) priority: Option<OsString>,
    pub(crate) max_priority: Option<OsString>,
    pub(crate) assignee: Option<OsString>,
    pub(crate) limit: Int,
    pub(crate) sort: Option<OsString>,
    pub(crate) uncontested: UncontestedMode,
    pub(crate) fields: Vec<OsString>,
}

impl Default for FilterArgs {
    fn default() -> FilterArgs {
        FilterArgs {
            issue_type: Vec::new(),
            label: Vec::new(),
            exclude_label: Vec::new(),
            priority: None,
            max_priority: None,
            assignee: None,
            limit: Int::from(0),
            sort: None,
            uncontested: UncontestedMode::All,
            fields: Vec::new(),
        }
    }
}

pub(crate) struct ListArgs {
    pub(crate) status: Vec<OsString>,
    pub(crate) all: bool,
    pub(crate) deferred: bool,
    pub(crate) title_contains: Option<OsString>,
    pub(crate) id: Vec<OsString>,
    pub(crate) parent: Option<OsString>,
    pub(crate) subtree: Option<OsString>,
    pub(crate) claim: ClaimScope,
    pub(crate) conflicted: ConflictedMode,
    pub(crate) offset: Int,
    pub(crate) filters: FilterArgs,
    pub(crate) lookup: Lookup,
}

pub(crate) struct ReadyArgs {
    pub(crate) root: Option<OsString>,
    pub(crate) epic: Option<OsString>,
    pub(crate) parent: Option<OsString>,
    pub(crate) filters: FilterArgs,
    pub(crate) lookup: Lookup,
}

pub(crate) struct ReadyScope {
    pub(crate) root: Option<IssueRef>,
    pub(crate) parent: Option<IssueRef>,
}

impl ReadyScope {
    pub(crate) fn beneath(root: Option<IssueRef>, parent: Option<IssueRef>) -> ReadyScope {
        ReadyScope { root, parent }
    }

    fn parse(args: &ReadyArgs) -> Result<ReadyScope, Failure> {
        let root = args.root.as_deref().or(args.epic.as_deref());
        Ok(ReadyScope {
            root: args.lookup.parse_optional(root)?,
            parent: args.lookup.parse_optional(args.parent.as_deref())?,
        })
    }
}

pub(crate) struct Ready<'s> {
    pub(crate) items: Vec<&'s Issue>,
    pub(crate) otherwise: NothingReady<'s>,
    pub(crate) metrics: Option<HashMap<EventId, IssueLeverage>>,
}

pub(crate) struct NothingReady<'s> {
    st: &'s State,
    held: Readiness<'s>,
    beneath: Option<BTreeSet<EventId>>,
    contested: HashSet<EventId>,
    filters: Filters,
}

impl NothingReady<'_> {
    pub(crate) fn line(self, output: OutputMode) -> Result<String, Failure> {
        if output == OutputMode::Json {
            return Ok(nothing_ready(
                self.st,
                &self.held,
                &self.contested,
                std::iter::empty(),
            ));
        }
        let unasked = Filters {
            status: Vec::new(),
            ..self.filters
        };
        let within = |uid| self.beneath.as_ref().is_none_or(|b| b.contains(&uid));
        let open = matching(self.st, &unasked)?.into_iter();
        Ok(nothing_ready(
            self.st,
            &self.held,
            &self.contested,
            open.filter(|i| within(i.uid())),
        ))
    }
}

fn values(given: &[OsString]) -> (Vec<String>, TextValidity) {
    let mut valid = TextValidity::Utf8;
    let kept = split_args(given)
        .into_iter()
        .filter_map(|value| {
            let text = value.into_string().ok();
            if text.is_none() {
                valid = TextValidity::Invalid;
            }
            text
        })
        .collect();
    (kept, valid)
}

pub(crate) fn build_filters(
    status: &[OsString],
    args: &FilterArgs,
    title_contains: Option<&OsString>,
    id: &[OsString],
    lookup: Lookup,
) -> Result<Filters, Failure> {
    let any_of = |given: &[OsString]| {
        let (kept, valid) = values(given);
        let unmatched = valid == TextValidity::Invalid && kept.is_empty();
        (kept, unmatched)
    };
    let (status, no_status) = any_of(status);
    let (issue_type, no_type) = any_of(&args.issue_type);
    let (id, no_id) = match lookup {
        Lookup::Key => {
            let (kept, unmatched) = any_of(id);
            let filter = if kept.is_empty() {
                IdFilter::Any
            } else {
                IdFilter::Keys(kept)
            };
            (filter, unmatched)
        }
        Lookup::Uid if id.is_empty() => (IdFilter::Any, false),
        Lookup::Uid => {
            let uids = split_comma_operands(id)
                .iter()
                .map(|raw| parse_uid_arg(raw))
                .collect::<Result<Vec<EventId>, Failure>>()?;
            (IdFilter::Uids(uids), false)
        }
    };
    let (label, labels_valid) = values(&args.label);
    let (exclude_label, _) = values(&args.exclude_label);
    let single = |value: Option<&OsString>| match value.map(|v| v.to_str()) {
        None => (None, false),
        Some(Some(text)) => (Some(text.to_owned()), false),
        Some(None) => (None, true),
    };
    let (assignee, no_assignee) = single(args.assignee.as_ref());
    let (title_contains, no_title) = single(title_contains);
    Ok(Filters {
        status,
        issue_type,
        label,
        exclude_label,
        priority: args.priority.clone(),
        max_priority: args.max_priority.clone(),
        assignee,
        title_contains,
        id,
        unmatched: no_status
            || no_type
            || no_id
            || labels_valid == TextValidity::Invalid
            || no_assignee
            || no_title,
        ..Filters::default()
    })
}

struct ListResult {
    issues: Vec<Value>,
    total: usize,
    limit: Int,
    offset: i64,
    has_more: bool,
}

impl From<ListResult> for Value {
    fn from(result: ListResult) -> Value {
        Fields::new()
            .with("issues", Value::Array(result.issues))
            .with("total", result.total as i64)
            .with("limit", result.limit)
            .with("offset", result.offset)
            .with("has_more", result.has_more)
            .into_value()
    }
}

pub(crate) fn list(ctx: &Context<'_>, args: &ListArgs) -> Result<Outcome, Failure> {
    if args.offset.as_i128() < 0 {
        return Err(Failure::new(
            Code::Validation,
            "--offset cannot be negative",
        ));
    }
    let sort = parse_sort(args.filters.sort.as_deref())?;
    let projected = parse_fields(&args.filters.fields)?;
    let parent = args.lookup.parse_optional(args.parent.as_deref())?;
    let subtree = args.lookup.parse_optional(args.subtree.as_deref())?;
    let claim = match args.claim {
        ClaimScope::Any => ClaimFilter::Any,
        ClaimScope::Unclaimed => ClaimFilter::Unclaimed,
        ClaimScope::Mine => {
            let replica = replica_id(&ctx.ws.settings)?;
            ClaimFilter::Mine(ctx.actor.label(replica.as_deref().unwrap_or("?")))
        }
    };
    let filters = Filters {
        all: args.all,
        deferred: args.deferred,
        parent,
        claim,
        ..build_filters(
            &args.status,
            &args.filters,
            args.title_contains.as_ref(),
            &args.id,
            args.lookup,
        )?
    };
    let st = view_outline(ctx.ws)?;
    need_tracker(&st)?;
    filterable(&st, &filters.status)?;
    let beneath = match &subtree {
        Some(root) => Some(st.descendants(root.resolve(&st)?.uid())),
        None => None,
    };
    let mut items: Vec<&Issue> = matching(&st, &filters)?
        .into_iter()
        .filter(|i| beneath.as_ref().is_none_or(|set| set.contains(&i.uid())))
        .filter(|i| args.conflicted == ConflictedMode::Any || !st.disputed_fields(i).is_empty())
        .collect();
    sort_items(&st, &mut items, sort);
    let total = items.len();
    let limit = &args.filters.limit;
    let (shown, left_out, offset) = slice_window(items, &args.offset, limit);
    let mut listed = listed(&st, &shown, "No issues");
    say_not_shown(&mut listed.lines, shown.len(), left_out, "issue", "issues");
    let has_more = (offset as usize).saturating_add(shown.len()) < total;
    let result = Value::from(ListResult {
        issues: listed.issues,
        total,
        limit: limit.clone(),
        offset,
        has_more,
    });
    let value = match projected.as_deref() {
        Some(fields) => project_value(result, fields),
        None => result,
    };
    Ok(Outcome::new(value, listed.lines).answered_from(st))
}

pub(crate) fn ready(ctx: &Context<'_>, args: &ReadyArgs) -> Result<Outcome, Failure> {
    let projected = parse_fields(&args.filters.fields)?;
    let scope = ReadyScope::parse(args)?;
    let me = if args.filters.uncontested == UncontestedMode::Uncontested {
        let replica = replica_id(&ctx.ws.settings)?;
        Some(ctx.actor.label(replica.as_deref().unwrap_or("?")))
    } else {
        None
    };
    let st = view_outline(ctx.ws)?;
    need_tracker(&st)?;
    let Ready {
        items,
        otherwise,
        metrics,
    } = ready_in(&st, &scope, &args.filters, me.as_ref())?;
    let nothing = if items.is_empty() {
        otherwise.line(ctx.output)?
    } else {
        String::new()
    };
    let (items, left_out) = first(items, &args.filters.limit);
    let (issues, mut lines) = format_ready(&st, &items, metrics.as_ref(), &nothing);
    say_not_shown(&mut lines, items.len(), left_out, "issue", "issues");
    let value = match projected.as_deref() {
        Some(fields) => project_value(Value::Array(issues), fields),
        None => Value::Array(issues),
    };
    Ok(Outcome::new(value, lines).answered_from(st))
}

fn format_ready(
    st: &State,
    items: &[&Issue],
    metrics: Option<&HashMap<EventId, IssueLeverage>>,
    empty: &str,
) -> (Vec<Value>, Vec<Line>) {
    let Some(metrics) = metrics else {
        let listed = listed(st, items, empty);
        return (listed.issues, listed.lines);
    };
    let mut values = Vec::with_capacity(items.len());
    let mut lines = Vec::with_capacity(items.len());
    for issue in items {
        let info = metrics.get(&issue.uid()).cloned().unwrap_or(IssueLeverage {
            effective_priority: issue.priority(),
            unblocks_now: 0,
            unblocks_transitive: 0,
            downstream_depth: 0,
            epic_remaining: None,
        });
        let mut line = row(st, issue);
        if let Some(tag) = leverage_tag(issue, &info) {
            line.push(Tone::Dim, format!("  [{tag}]"));
        }
        lines.push(line);
        values.push(
            st.brief(issue)
                .into_fields()
                .with("leverage", Value::from(&info))
                .into_value(),
        );
    }
    if lines.is_empty() {
        lines.push(empty.into());
    }
    (values, lines)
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
        parts.push(format!("{remaining} left in epic"));
    }
    (!parts.is_empty()).then(|| parts.join(" · "))
}

pub(crate) fn ready_in<'s>(
    st: &'s State,
    scope: &ReadyScope,
    args: &FilterArgs,
    me: Option<&Label>,
) -> Result<Ready<'s>, Failure> {
    let sort = parse_sort(args.sort.as_deref())?;
    let beneath = match &scope.root {
        Some(root) => Some(st.descendants(root.resolve(st)?.uid())),
        None => None,
    };
    let filters = Filters {
        status: vec![status::OPEN.to_owned()],
        parent: scope.parent.clone(),
        ..build_filters(&[], args, None, &[], Lookup::Key)?
    };
    let contested = if args.uncontested == UncontestedMode::Uncontested {
        contested_members(st, me)
    } else {
        HashSet::new()
    };
    let held = st.readiness();
    let mut items: Vec<&Issue> = {
        let within = |uid| beneath.as_ref().is_none_or(|b| b.contains(&uid));
        matching(st, &filters)?
            .into_iter()
            .filter(|i| within(i.uid()))
            .filter(|i| st.is_ready(&held, i))
            .filter(|i| !contested.contains(&i.uid()))
            .collect()
    };
    let metrics = sort_items(st, &mut items, sort);
    let otherwise = NothingReady {
        st,
        held,
        beneath,
        contested,
        filters,
    };
    Ok(Ready {
        items,
        otherwise,
        metrics,
    })
}

fn sort_items(
    st: &State,
    items: &mut [&Issue],
    sort: SortOrder,
) -> Option<HashMap<EventId, IssueLeverage>> {
    match sort {
        SortOrder::Priority => {
            beadroll_core::query::sort_for_listing(items);
            None
        }
        SortOrder::Recent => {
            beadroll_core::query::sort_recent(items);
            None
        }
        SortOrder::Leverage | SortOrder::EpicFinish => {
            if items.is_empty() {
                return None;
            }
            let leverage = st.leverage();
            Some(leverage.sort_with_metrics(items, sort))
        }
    }
}

fn contested_members(st: &State, me: Option<&Label>) -> HashSet<EventId> {
    let foreign_held: Vec<EventId> = st
        .issues()
        .filter(|i| !st.is_done(i))
        .filter(|issue| {
            issue
                .claim()
                .is_some_and(|c| me.is_none_or(|own| !own.is(&c.owner)))
                || issue
                    .provisional_claims()
                    .iter()
                    .any(|p| me.is_none_or(|own| !own.is(&p.owner)))
        })
        .map(Issue::uid)
        .collect();
    if foreign_held.is_empty() {
        return HashSet::new();
    }
    let mut stack: Vec<EventId> = foreign_held
        .iter()
        .copied()
        .filter(|uid| st.issue(*uid).is_some_and(|i| i.issue_type() == "epic"))
        .chain(
            st.ancestor_epics_of(&foreign_held)
                .into_iter()
                .map(Issue::uid),
        )
        .collect();
    let mut excluded = HashSet::new();
    while let Some(uid) = stack.pop() {
        if !excluded.insert(uid) {
            continue;
        }
        stack.extend(st.children(uid).iter().copied());
    }
    excluded
}
