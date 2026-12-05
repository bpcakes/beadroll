use std::collections::BTreeSet;
use std::ffi::OsString;

use beadroll_core::event::status;
use beadroll_core::id::EventId;
use beadroll_core::json::{Fields, Int, Value};
use beadroll_core::query::Readiness;
use beadroll_core::state::{Issue, State};
use beadroll_store::view_outline;

use super::args::{TextValidity, resolve_arg};
use super::select::{matching, nothing_ready};
use super::statuses::filterable;
use super::{
    Context, Failure, Filters, Outcome, OutputMode, first, listed, need_tracker, say_not_shown,
    select, split_args,
};

pub(crate) struct FilterArgs {
    pub(crate) issue_type: Vec<OsString>,
    pub(crate) label: Vec<OsString>,
    pub(crate) priority: Option<OsString>,
    pub(crate) assignee: Option<OsString>,
    pub(crate) limit: Int,
}

pub(crate) struct ListArgs {
    pub(crate) status: Vec<OsString>,
    pub(crate) all: bool,
    pub(crate) deferred: bool,
    pub(crate) title_contains: Option<OsString>,
    pub(crate) id: Vec<OsString>,
    pub(crate) parent: Option<OsString>,
    pub(crate) filters: FilterArgs,
}

pub(crate) struct ReadyArgs {
    pub(crate) root: Option<OsString>,
    pub(crate) epic: Option<OsString>,
    pub(crate) parent: Option<OsString>,
    pub(crate) filters: FilterArgs,
}

impl ReadyArgs {
    pub(crate) fn beneath(root: Option<OsString>) -> ReadyArgs {
        ReadyArgs {
            root,
            epic: None,
            parent: None,
            filters: FilterArgs {
                issue_type: Vec::new(),
                label: Vec::new(),
                priority: None,
                assignee: None,
                limit: Int::from(0),
            },
        }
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
) -> Filters {
    let any_of = |given: &[OsString]| {
        let (kept, valid) = values(given);
        let unmatched = valid == TextValidity::Invalid && kept.is_empty();
        (kept, unmatched)
    };
    let (status, no_status) = any_of(status);
    let (issue_type, no_type) = any_of(&args.issue_type);
    let (id, no_id) = any_of(id);
    let (label, labels_valid) = values(&args.label);
    let single = |value: Option<&OsString>| match value.map(|v| v.to_str()) {
        None => (None, false),
        Some(Some(text)) => (Some(text.to_owned()), false),
        Some(None) => (None, true),
    };
    let (assignee, no_assignee) = single(args.assignee.as_ref());
    let (title_contains, no_title) = single(title_contains);
    Filters {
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
    }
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
    let st = view_outline(ctx.ws)?;
    need_tracker(&st)?;
    let filters = Filters {
        all: args.all,
        deferred: args.deferred,
        parent: args.parent.clone(),
        ..filters(
            &args.status,
            &args.filters,
            args.title_contains.as_ref(),
            &args.id,
        )
    };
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
    Ok(Outcome::new(result, listed.lines).answered_from(st))
}

pub(crate) fn ready(ctx: &Context<'_>, args: &ReadyArgs) -> Result<Outcome, Failure> {
    let st = view_outline(ctx.ws)?;
    need_tracker(&st)?;
    let listed = {
        let Ready { items, otherwise } = ready_in(&st, args)?;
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
    Ok(Outcome::new(Value::Array(listed.issues), listed.lines).answered_from(st))
}

pub(crate) fn ready_in<'s>(st: &'s State, args: &ReadyArgs) -> Result<Ready<'s>, Failure> {
    let root = args.root.as_ref().or(args.epic.as_ref());
    let beneath = match root {
        Some(root) => Some(st.descendants(resolve_arg(st, root)?.uid())),
        None => None,
    };
    let filters = Filters {
        status: vec![status::OPEN.to_owned()],
        parent: args.parent.clone(),
        ..filters(&[], &args.filters, None, &[])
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
