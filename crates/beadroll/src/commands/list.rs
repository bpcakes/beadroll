use std::collections::BTreeSet;
use std::ffi::OsString;

use beadroll_core::event::status;
use beadroll_core::id::EventId;
use beadroll_core::json::{Fields, Int, Value};
use beadroll_core::query::Readiness;
use beadroll_core::state::{Issue, State};
use beadroll_store::view_outline;

use super::args::TextValidity;
use super::select::{IdFilter, matching, nothing_ready};
use super::statuses::filterable;
use super::{
    BRIEF_FIELDS, Context, Failure, Filters, IssueRef, Lookup, Outcome, OutputMode, ProjectTarget,
    first, listed, need_tracker, parse_fields, parse_uid_arg, say_not_shown, select, split_args,
    split_comma_operands,
};

pub(crate) struct FilterArgs {
    pub(crate) issue_type: Vec<OsString>,
    pub(crate) label: Vec<OsString>,
    pub(crate) priority: Option<OsString>,
    pub(crate) assignee: Option<OsString>,
    pub(crate) limit: Int,
    pub(crate) fields: Vec<OsString>,
}

impl Default for FilterArgs {
    fn default() -> FilterArgs {
        FilterArgs {
            issue_type: Vec::new(),
            label: Vec::new(),
            priority: None,
            assignee: None,
            limit: Int::from(0),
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
    pub(crate) fn beneath(root: Option<IssueRef>) -> ReadyScope {
        ReadyScope { root, parent: None }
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
}

pub(crate) struct NothingReady<'s> {
    st: &'s State,
    held: Readiness<'s>,
    beneath: Option<BTreeSet<EventId>>,
    filters: Filters,
}

impl NothingReady<'_> {
    pub(crate) fn line(self, output: OutputMode) -> Result<String, Failure> {
        if output == OutputMode::Json {
            return Ok(nothing_ready(&self.held, std::iter::empty()));
        }
        let unasked = Filters {
            status: Vec::new(),
            ..self.filters
        };
        let within = |uid| self.beneath.as_ref().is_none_or(|b| b.contains(&uid));
        let open = matching(self.st, &unasked)?.into_iter();
        Ok(nothing_ready(&self.held, open.filter(|i| within(i.uid()))))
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

fn filters(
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
        priority: args.priority.clone(),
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
    let projected = parse_fields(&args.filters.fields, BRIEF_FIELDS)?;
    let parent = args.lookup.parse_optional(args.parent.as_deref())?;
    let filters = Filters {
        all: args.all,
        deferred: args.deferred,
        parent,
        ..filters(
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
    let items = select(&st, &filters)?;
    let total = items.len();
    let limit = &args.filters.limit;
    let (shown, left_out) = first(items, limit);
    let mut listed = listed(&st, &shown, "No issues");
    say_not_shown(&mut listed.lines, shown.len(), left_out, "issue", "issues");
    let result = ListResult {
        issues: listed.issues,
        total,
        limit: limit.clone(),
        offset: 0,
        has_more: shown.len() < total,
    };
    Ok(Outcome::new(result, listed.lines)
        .projected(projected, ProjectTarget::ArrayKey("issues"))
        .answered_from(st))
}

pub(crate) fn ready(ctx: &Context<'_>, args: &ReadyArgs) -> Result<Outcome, Failure> {
    let projected = parse_fields(&args.filters.fields, BRIEF_FIELDS)?;
    let scope = ReadyScope::parse(args)?;
    let st = view_outline(ctx.ws)?;
    need_tracker(&st)?;
    let listed = {
        let Ready { items, otherwise } = ready_in(&st, &scope, &args.filters)?;
        let nothing = if items.is_empty() {
            otherwise.line(ctx.output)?
        } else {
            String::new()
        };
        let (items, left_out) = first(items, &args.filters.limit);
        let mut listed = listed(&st, &items, &nothing);
        say_not_shown(&mut listed.lines, items.len(), left_out, "issue", "issues");
        listed
    };
    Ok(Outcome::new(Value::Array(listed.issues), listed.lines)
        .projected(projected, ProjectTarget::Root)
        .answered_from(st))
}

pub(crate) fn ready_in<'s>(
    st: &'s State,
    scope: &ReadyScope,
    args: &FilterArgs,
) -> Result<Ready<'s>, Failure> {
    let beneath = match &scope.root {
        Some(root) => Some(st.descendants(root.resolve(st)?.uid())),
        None => None,
    };
    let filters = Filters {
        status: vec![status::OPEN.to_owned()],
        parent: scope.parent.clone(),
        ..filters(&[], args, None, &[], Lookup::Key)?
    };
    let held = st.readiness();
    let items: Vec<_> = {
        let within = |uid| beneath.as_ref().is_none_or(|b| b.contains(&uid));
        select(st, &filters)?
            .into_iter()
            .filter(|i| within(i.uid()))
            .filter(|i| st.is_ready(&held, i))
            .collect()
    };
    let otherwise = NothingReady {
        st,
        held,
        beneath,
        filters,
    };
    Ok(Ready { items, otherwise })
}
