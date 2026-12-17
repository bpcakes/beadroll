mod count;
mod filters;
mod landed;
mod render;

use std::collections::{BTreeSet, HashMap, HashSet};

use beadroll_core::event::status;
use beadroll_core::id::EventId;
use beadroll_core::json::Fields;
use beadroll_core::query::{IssueLeverage, Readiness, SortOrder, Subtree};
use beadroll_core::state::{Issue, State};
use beadroll_store::{Label, replica_id};

pub(crate) use count::{CountBy, count};
pub(crate) use filters::{
    ClaimScope, ConflictedMode, ExcludePolicy, FilterArgs, ListArgs, ReadyArgs, ReadyScope,
    UncontestedMode, build_filters, partition_excluded, ready_excluded_warning,
    validate_ready_filters,
};
pub(crate) use landed::{LandedReadySet, LandedResolution, detect_landed_ready};
pub(crate) use render::leverage_tag;

use super::select::{ClaimFilter, matching, nothing_ready, page_end, slice_window};
use super::statuses::filterable;
use super::{
    BRIEF_FIELDS, Context, Failure, Filters, Lookup, OutputMode, READY_FIELDS, Reply, first,
    parse_fields, parse_sort,
};

pub(crate) struct Ready<'s> {
    pub(crate) items: Vec<&'s Issue>,
    pub(crate) excluded_count: usize,
    pub(crate) otherwise: NothingReady<'s>,
    pub(crate) metrics: Option<HashMap<EventId, IssueLeverage>>,
}

pub(crate) struct NothingReady<'s> {
    st: &'s State,
    held: Readiness<'s>,
    beneath: Option<BTreeSet<EventId>>,
    contested: HashSet<EventId>,
    config_excluded: HashSet<EventId>,
    filters: Filters,
}

impl NothingReady<'_> {
    pub(crate) fn line(self, output: OutputMode) -> Result<String, Failure> {
        if output == OutputMode::Json {
            return Ok(nothing_ready(
                self.st,
                &self.held,
                &self.contested,
                &self.config_excluded,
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
            &self.config_excluded,
            open.filter(|i| within(i.uid())),
        ))
    }
}

pub(crate) fn list(ctx: &Context<'_>, args: &ListArgs) -> Result<Reply, Failure> {
    let sort = parse_sort(args.filters.sort.as_deref())?;
    let projected = parse_fields(&args.filters.fields, BRIEF_FIELDS)?;
    with_matches(ctx, args, |st, mut items| {
        let limit = &args.filters.limit;
        let end = page_end(Some(&args.offset), limit);
        sort_items(st, None, &mut items, sort, end);
        let total = items.len();
        let (shown, left_out, offset) = slice_window(items, &args.offset, limit);
        match ctx.output {
            OutputMode::Human => Ok(render::human(
                st,
                &shown,
                left_out,
                "No issues",
                None,
                None,
                0,
            )),
            OutputMode::Json => {
                let has_more = (offset as usize).saturating_add(shown.len()) < total;
                let page = Fields::new()
                    .with("total", total as i64)
                    .with("limit", limit.clone())
                    .with("offset", offset)
                    .with("has_more", has_more)
                    .into_object();
                render::json(st, &shown, projected.as_deref(), None, None, Some(page))
            }
        }
    })
}

fn with_matches(
    ctx: &Context<'_>,
    args: &ListArgs,
    render: impl FnOnce(&State, Vec<&Issue>) -> Result<Reply, Failure>,
) -> Result<Reply, Failure> {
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
    let mut items = matching(&st, &filters)?;
    if let Some(beneath) = beneath {
        items.retain(|issue| beneath.contains(&issue.uid()));
    }
    if args.conflicted == ConflictedMode::Only {
        items.retain(|issue| !st.disputed_fields(issue).is_empty());
    }
    Ok(render(&st, items)?.answered_from(st))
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
    let configured = ctx.ws.config.ready_exclude_labels();
    let Ready {
        items,
        excluded_count,
        otherwise,
        metrics,
    } = ready_in(
        &st,
        &scope,
        &args.filters,
        me.as_ref(),
        &configured,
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
                if had_items { excluded_count } else { 0 },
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
            .with_json_warning(ready_excluded_warning(excluded_count, &configured))
        }
    };
    Ok(reply.answered_from(st))
}

pub(crate) fn ready_in<'s>(
    st: &'s State,
    scope: &ReadyScope,
    args: &FilterArgs,
    me: Option<&Label>,
    config_exclusions: &[&str],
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
    let within = |uid| beneath.as_ref().is_none_or(|b| b.contains(&uid));
    let candidates = matching(st, &filters)?.into_iter().filter(|issue| {
        within(issue.uid()) && st.is_ready(&held, issue) && !contested.contains(&issue.uid())
    });
    let (mut items, config_excluded) =
        partition_excluded(candidates, config_exclusions, args.exclude_policy);
    let excluded_count = config_excluded.len();
    let metrics = sort_items(st, Some(&held), &mut items, sort, end);
    let otherwise = NothingReady {
        st,
        held,
        beneath,
        contested,
        config_excluded,
        filters,
    };
    Ok(Ready {
        items,
        excluded_count,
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
