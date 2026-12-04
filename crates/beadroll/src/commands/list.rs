//! `bead list` and `bead ready`.

use std::collections::BTreeSet;
use std::ffi::OsString;

use beadroll_core::event::status;
use beadroll_core::id::EventId;
use beadroll_core::json::{Int, Object, Value};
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

/// The filters `list` and `ready` take, as given.
pub(crate) struct FilterArgs {
    pub(crate) issue_type: Vec<OsString>,
    pub(crate) label: Vec<OsString>,
    pub(crate) priority: Option<OsString>,
    pub(crate) assignee: Option<OsString>,
    pub(crate) limit: Int,
}

/// `list`'s arguments.
pub(crate) struct ListArgs {
    pub(crate) status: Vec<OsString>,
    pub(crate) all: bool,
    pub(crate) deferred: bool,
    pub(crate) title_contains: Option<OsString>,
    pub(crate) id: Vec<OsString>,
    pub(crate) parent: Option<OsString>,
    pub(crate) filters: FilterArgs,
}

/// `ready`'s arguments: one scope at most (the parser refuses more).
pub(crate) struct ReadyArgs {
    pub(crate) root: Option<OsString>,
    pub(crate) epic: Option<OsString>,
    pub(crate) parent: Option<OsString>,
    pub(crate) filters: FilterArgs,
}

impl ReadyArgs {
    /// `ready [ROOT]` with no filter and no limit: what `claim --next [ROOT]` takes the first of.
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

/// What `ready` finds in a state ([`ready_in`]).
pub(crate) struct Ready<'s> {
    /// The ready issues, in `ready`'s order, before its limit.
    pub(crate) items: Vec<&'s Issue>,
    /// What to say when there are none.
    pub(crate) otherwise: NothingReady<'s>,
}

/// What `ready` says when it lists nothing, left unread until it is asked for.
pub(crate) struct NothingReady<'s> {
    st: &'s State,
    held: Readiness<'s>,
    beneath: Option<BTreeSet<EventId>>,
    filters: Filters,
}

impl NothingReady<'_> {
    /// The line that says nothing is ready. For a reader it says why (`select::nothing_ready`), of
    /// the issues of any status `list` shows unasked, in the same scope and under the same
    /// filters, which are read only now; `--json` prints no line, so it gets the plain one.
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

/// Filter values from the command line, split at commas: those that are UTF-8, and whether every
/// one given was (one that is not matches no issue).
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

/// The filters `list` and `ready` share from their arguments. A list of values any of which an
/// issue may have (statuses, types, ids) matches nothing when no value given is UTF-8; labels,
/// every one of which an issue must have, and the assignee and title match nothing when one is not.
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

/// Issues (open ones by default), by priority, creation time and key; `--limit 0` lists them all,
/// and the text says how many a limit left out ([`say_not_shown`]). A status no issue can have is
/// refused ([`filterable`]), never answered as a tracker without issues is.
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
    let (issues, mut lines) = listed(&st, &shown, "No issues");
    say_not_shown(&mut lines, shown.len(), left_out, "issue", "issues");
    let mut result = Object::new();
    result.insert("issues".into(), issues);
    result.insert("total".into(), Value::from(total as i64));
    result.insert("limit".into(), Value::Int(limit.clone()));
    result.insert("offset".into(), Value::from(0));
    result.insert("has_more".into(), Value::Bool(shown.len() < total));
    Ok(Outcome::new(result, lines).answered_from(st))
}

/// Open issues nobody holds, nothing blocks and whose status is not disputed; with a scope, only
/// those beneath it. The scope decides membership only: readiness is judged on the whole tracker,
/// so a blocker outside it (on the root, an ancestor or a second parent) still holds an issue
/// inside it, and once for every issue (`State::readiness`, roll-lqjj.19) rather than candidate by
/// candidate. With none to list, the text says why of the issues in the same scope and under the
/// same filters that are not done or deferred: how many are blocked, by that same judgement, and
/// how many held (`select::nothing_ready`); `--json` is the empty array either way.
pub(crate) fn ready(ctx: &Context<'_>, args: &ReadyArgs) -> Result<Outcome, Failure> {
    let st = view_outline(ctx.ws)?;
    need_tracker(&st)?;
    let (result, lines) = {
        let Ready { items, otherwise } = ready_in(&st, args)?;
        let nothing = if items.is_empty() {
            otherwise.line(ctx.output)?
        } else {
            String::new()
        };
        let (items, left_out) = first(items, &args.filters.limit);
        let (result, mut lines) = listed(&st, &items, &nothing);
        say_not_shown(&mut lines, items.len(), left_out, "issue", "issues");
        (result, lines)
    };
    Ok(Outcome::new(result, lines).answered_from(st))
}

/// What [`ready`] lists of `st`, whichever state that is: the one a reading command views, or the
/// one a claim's transaction decides on (`claim --next`), so that both judge and order alike, and
/// say the same when there is nothing.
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
