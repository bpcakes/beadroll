mod landed;
mod render;

use std::collections::{BTreeSet, HashMap, HashSet};
use std::ffi::OsString;

use beadroll_core::code::Code;
use beadroll_core::event::status;
use beadroll_core::id::EventId;
use beadroll_core::json::{Fields, Int};
use beadroll_core::query::{IssueLeverage, Readiness, SortOrder, Subtree};
use beadroll_core::state::{Issue, State};
use beadroll_store::{Label, replica_id};

pub(crate) use landed::{LandedReadySet, LandedResolution, detect_landed_ready};
pub(crate) use render::leverage_tag;

use super::args::{TextValidity, parse_priority_arg};
use super::select::{ClaimFilter, IdFilter, matching, nothing_ready, page_end, slice_window};
use super::statuses::filterable;
use super::{
    BRIEF_FIELDS, Context, Failure, Filters, IssueRef, Lookup, OutputMode, READY_FIELDS, Reply,
    first, holds_nothing, parse_fields, parse_sort, parse_uid_arg, split_args,
    split_comma_operands,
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

pub(crate) fn list(ctx: &Context<'_>, args: &ListArgs) -> Result<Reply, Failure> {
    let sort = parse_sort(args.filters.sort.as_deref())?;
    let projected = parse_fields(&args.filters.fields, BRIEF_FIELDS)?;
    let parent = args.lookup.parse_optional(args.parent.as_deref())?;
    let subtree = args.lookup.parse_optional(args.subtree.as_deref())?;
    let claim = match args.claim {
        ClaimScope::Any => ClaimFilter::Any,
        ClaimScope::Unclaimed => ClaimFilter::Unclaimed,
        ClaimScope::Mine => {
            let replica = replica_id(&ctx.ws.settings)?;
            ClaimFilter::Mine(ctx.actor.label(replica))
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
    let st = ctx.tracker_outline()?;
    filterable(&st, &filters.status)?;
    let beneath = match &subtree {
        Some(root) => Some(st.subtree(root.resolve(&st)?.uid(), Subtree::IncludingRoot)),
        None => None,
    };
    let mut items: Vec<&Issue> = matching(&st, &filters)?
        .into_iter()
        .filter(|i| beneath.as_ref().is_none_or(|set| set.contains(&i.uid())))
        .filter(|i| args.conflicted == ConflictedMode::Any || !st.disputed_fields(i).is_empty())
        .collect();
    let limit = &args.filters.limit;
    let end = page_end(Some(&args.offset), limit);
    sort_items(&st, None, &mut items, sort, end);
    let total = items.len();
    let (shown, left_out, offset) = slice_window(items, &args.offset, limit);
    let reply = match ctx.output {
        OutputMode::Human => render::human(&st, &shown, left_out, "No issues", None, None),
        OutputMode::Json => {
            let has_more = (offset as usize).saturating_add(shown.len()) < total;
            let page = Fields::new()
                .with("total", total as i64)
                .with("limit", limit.clone())
                .with("offset", offset)
                .with("has_more", has_more)
                .into_object();
            render::json(&st, &shown, projected.as_deref(), None, None, Some(page))?
        }
    };
    Ok(reply.answered_from(st))
}

pub(crate) fn ready(ctx: &Context<'_>, args: &ReadyArgs) -> Result<Reply, Failure> {
    let projected = parse_fields(&args.filters.fields, READY_FIELDS)?;
    let scope = ReadyScope::parse(args)?;
    let me = if args.filters.uncontested == UncontestedMode::Uncontested {
        let replica = replica_id(&ctx.ws.settings)?;
        Some(ctx.actor.label(replica))
    } else {
        None
    };
    let st = ctx.tracker_outline()?;
    let Ready {
        items,
        otherwise,
        metrics,
    } = ready_in(
        &st,
        &scope,
        &args.filters,
        me.as_ref(),
        page_end(None, &args.filters.limit),
    )?;
    let had_items = !items.is_empty();
    let (items, left_out) = first(items, &args.filters.limit);
    let need_landed = match ctx.output {
        OutputMode::Human => true,
        OutputMode::Json => projected
            .as_deref()
            .is_none_or(|names| names.iter().any(|name| name == "landed")),
    };
    let landed = if need_landed {
        detect_landed_ready(&ctx.ws.settings, &items, LandedResolution::WithMergeCommit)
    } else {
        LandedReadySet::default()
    };
    let reply = match ctx.output {
        OutputMode::Human => {
            let nothing = if had_items {
                String::new()
            } else {
                otherwise.line(ctx.output)?
            };
            render::human(
                &st,
                &items,
                left_out,
                &nothing,
                metrics.as_ref(),
                Some(&landed),
            )
        }
        OutputMode::Json => {
            let metrics = match projected.as_deref() {
                Some(names) if !names.iter().any(|name| name == "leverage") => None,
                Some(_) if metrics.is_none() && !items.is_empty() => {
                    Some(st.leverage_with(&otherwise.held).metrics_for(&items))
                }
                _ => metrics,
            };
            render::json(
                &st,
                &items,
                projected.as_deref(),
                metrics.as_ref(),
                Some(&landed),
                None,
            )?
        }
    };
    Ok(reply.answered_from(st))
}

pub(crate) fn validate_ready_filters(args: &FilterArgs) -> Result<(), Failure> {
    parse_sort(args.sort.as_deref())?;
    if let Some(priority) = &args.priority {
        parse_priority_arg(priority)?;
    }
    if let Some(max_priority) = &args.max_priority {
        parse_priority_arg(max_priority)?;
    }
    if args
        .assignee
        .as_deref()
        .and_then(|value| value.to_str())
        .is_some_and(holds_nothing)
    {
        return Err(Failure::new(Code::Validation, "--assignee needs a name"));
    }
    Ok(())
}

pub(crate) fn ready_in<'s>(
    st: &'s State,
    scope: &ReadyScope,
    args: &FilterArgs,
    me: Option<&Label>,
    end: Option<usize>,
) -> Result<Ready<'s>, Failure> {
    let sort = parse_sort(args.sort.as_deref())?;
    let beneath = match &scope.root {
        Some(root) => Some(st.subtree(root.resolve(st)?.uid(), Subtree::DescendantsOnly)),
        None => None,
    };
    let filters = Filters {
        status: vec![status::OPEN.to_owned()],
        parent: scope.parent.clone(),
        ..build_filters(&[], args, None, &[], Lookup::Key)?
    };
    let contested = if args.uncontested == UncontestedMode::Uncontested {
        st.contested_descendants(|owner| me.is_none_or(|own| !own.is(owner)))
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
    let metrics = sort_items(st, Some(&held), &mut items, sort, end);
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
    readiness: Option<&Readiness<'_>>,
    items: &mut [&Issue],
    sort: SortOrder,
    end: Option<usize>,
) -> Option<HashMap<EventId, IssueLeverage>> {
    match sort {
        SortOrder::Priority => {
            match end {
                Some(n) => beadroll_core::query::sort_for_listing_prefix(items, n),
                None => beadroll_core::query::sort_for_listing(items),
            }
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
            match readiness {
                Some(held) => Some(st.leverage_with(held).sort_with_metrics(items, sort)),
                None => {
                    let held = st.readiness();
                    st.leverage_with(&held).sort(items, sort);
                    None
                }
            }
        }
    }
}

#[cfg(test)]
mod tests;
