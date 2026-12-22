use std::collections::HashSet;
use std::ffi::OsString;

use beadroll_core::code::Code;
use beadroll_core::id::EventId;
use beadroll_core::json::{Fields, Int, Value};
use beadroll_core::state::Issue;

use super::super::args::{TextValidity, parse_priority_arg};
use super::super::select::{Filters, IdFilter};
use super::super::{
    Failure, IssueRef, Lookup, counted, holds_nothing, parse_sort, parse_uid_arg, split_args,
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

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum ExcludePolicy {
    #[default]
    ApplyConfig,
    IncludeAll,
}

pub(crate) struct FilterArgs {
    pub(crate) issue_type: Vec<OsString>,
    pub(crate) label: Vec<OsString>,
    pub(crate) label_any: Vec<OsString>,
    pub(crate) exclude_label: Vec<OsString>,
    pub(crate) priority: Option<OsString>,
    pub(crate) max_priority: Option<OsString>,
    pub(crate) assignee: Option<OsString>,
    pub(crate) limit: Int,
    pub(crate) sort: Option<OsString>,
    pub(crate) uncontested: UncontestedMode,
    pub(crate) exclude_policy: ExcludePolicy,
    pub(crate) fields: Vec<OsString>,
}

impl Default for FilterArgs {
    fn default() -> FilterArgs {
        FilterArgs {
            issue_type: Vec::new(),
            label: Vec::new(),
            label_any: Vec::new(),
            exclude_label: Vec::new(),
            priority: None,
            max_priority: None,
            assignee: None,
            limit: Int::from(0),
            sort: None,
            uncontested: UncontestedMode::All,
            exclude_policy: ExcludePolicy::ApplyConfig,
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
    pub(crate) limit: Option<Int>,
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

    pub(super) fn parse(args: &ReadyArgs) -> Result<ReadyScope, Failure> {
        let root = args.root.as_deref().or(args.epic.as_deref());
        Ok(ReadyScope {
            root: args.lookup.parse_optional(root)?,
            parent: args.lookup.parse_optional(args.parent.as_deref())?,
        })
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
    validate_label_any(&args.label_any)?;
    let (label_any, no_label_any) = any_of(&args.label_any);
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
        label_any,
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
            || no_label_any
            || no_assignee
            || no_title,
        ..Filters::default()
    })
}

pub(crate) fn partition_excluded<'s>(
    candidates: impl IntoIterator<Item = &'s Issue>,
    configured: &[&str],
    policy: ExcludePolicy,
) -> (Vec<&'s Issue>, HashSet<EventId>) {
    let apply = policy == ExcludePolicy::ApplyConfig && !configured.is_empty();
    let mut kept = Vec::new();
    let mut excluded = HashSet::new();
    for issue in candidates {
        if apply && issue.matches_any_label(configured) {
            excluded.insert(issue.uid());
        } else {
            kept.push(issue);
        }
    }
    (kept, excluded)
}

pub(crate) fn ready_excluded_notice(excluded_count: usize) -> String {
    let pronoun = if excluded_count == 1 { "it" } else { "them" };
    format!(
        "{} excluded by config (--include-excluded shows {pronoun})",
        counted(excluded_count, "ready issue", "ready issues"),
    )
}

pub(crate) fn ready_excluded_warning(excluded_count: usize, configured: &[&str]) -> Option<Value> {
    if excluded_count == 0 {
        return None;
    }
    let pronoun = if excluded_count == 1 { "it" } else { "them" };
    let warning = Fields::new()
        .with("code", "READY_EXCLUDED")
        .with("message", ready_excluded_notice(excluded_count))
        .with("ready_excluded_count", excluded_count as i64)
        .with("ready_exclude_labels", configured.to_vec())
        .with(
            "hint",
            format!("pass --include-excluded to include {pronoun}"),
        );
    Some(Fields::new().with("warning", warning).into_value())
}

fn validate_label_any(given: &[OsString]) -> Result<(), Failure> {
    if !given.is_empty() && split_args(given).is_empty() {
        return Err(Failure::new(
            Code::Validation,
            "--label-any needs at least one label",
        ));
    }
    Ok(())
}

pub(crate) fn validate_ready_filters(args: &FilterArgs) -> Result<(), Failure> {
    parse_sort(args.sort.as_deref())?;
    validate_label_any(&args.label_any)?;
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
