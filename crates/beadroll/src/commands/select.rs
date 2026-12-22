use std::collections::{BTreeSet, HashSet};
use std::ffi::OsString;

use beadroll_core::code::Code;
use beadroll_core::event::{DONE, Field, PARENT_CHILD, status};
use beadroll_core::id::EventId;
use beadroll_core::json::{Int, Value};
use beadroll_core::op::IntegerField;
use beadroll_core::query::Readiness;
use beadroll_core::state::{HydratedIssue, Issue, State, Target};
use beadroll_store::Label;

use super::args::parse_priority_arg;
use super::statuses::EVERY_STATUS;
use super::{Failure, IssueRef, Line, Tone, holds_nothing, resolve_uid};

#[derive(Default)]
pub(crate) enum IdFilter {
    #[default]
    Any,
    Keys(Vec<String>),
    Uids(Vec<EventId>),
}

#[derive(Default)]
pub(crate) enum ClaimFilter {
    #[default]
    Any,
    Mine(Label),
    Unclaimed,
}

#[derive(Default)]
pub(crate) struct Filters {
    pub(crate) status: Vec<String>,
    pub(crate) all: bool,
    pub(crate) deferred: bool,
    pub(crate) issue_type: Vec<String>,
    pub(crate) label: Vec<String>,
    pub(crate) label_any: Vec<String>,
    pub(crate) exclude_label: Vec<String>,
    pub(crate) priority: Option<OsString>,
    pub(crate) max_priority: Option<OsString>,
    pub(crate) assignee: Option<String>,
    pub(crate) title_contains: Option<String>,
    pub(crate) id: IdFilter,
    pub(crate) parent: Option<IssueRef>,
    pub(crate) claim: ClaimFilter,
    pub(crate) unmatched: bool,
}

struct Criteria<'a> {
    statuses: &'a [String],
    every_status: bool,
    all: bool,
    deferred: bool,
    types: Option<&'a [String]>,
    labels: Option<&'a [String]>,
    label_any: Option<&'a [String]>,
    exclude_labels: Option<&'a [String]>,
    priority: Option<IntegerField>,
    max_priority: Option<IntegerField>,
    assignee: Option<&'a str>,
    title_needle: Option<String>,
    keys: Option<HashSet<&'a str>>,
    parent: Option<Target>,
    claim: &'a ClaimFilter,
}

impl Criteria<'_> {
    fn matches(&self, issue: &Issue) -> Result<bool, Failure> {
        let status = issue.status();
        if !self.statuses.is_empty() && !self.every_status {
            if !self.statuses.iter().any(|s| s == status) {
                return Ok(false);
            }
        } else if !self.every_status
            && !self.all
            && (DONE.contains(&status) || (status == status::DEFERRED && !self.deferred))
        {
            return Ok(false);
        }
        if let Some(types) = &self.types
            && !types.iter().any(|t| t == issue.issue_type())
        {
            return Ok(false);
        }
        if let Some(labels) = &self.labels
            && !labels.iter().all(|l| issue.matches_label(l))
        {
            return Ok(false);
        }
        if let Some(label_any) = &self.label_any
            && !label_any.iter().any(|l| issue.matches_label(l))
        {
            return Ok(false);
        }
        if let Some(excluded) = &self.exclude_labels
            && excluded.iter().any(|l| issue.matches_label(l))
        {
            return Ok(false);
        }
        if self
            .priority
            .as_ref()
            .is_some_and(|priority| issue.priority() != *priority)
        {
            return Ok(false);
        }
        if self
            .max_priority
            .as_ref()
            .is_some_and(|max| issue.priority() > *max)
        {
            return Ok(false);
        }
        if !claim_matches(issue, self.claim) {
            return Ok(false);
        }
        if let Some(assignee) = self.assignee {
            let held = issue
                .read_field(Field::Assignee)?
                .filter(|value| **value != Value::Null);
            if held != Some(&Value::from(assignee)) {
                return Ok(false);
            }
        }
        if let Some(needle) = &self.title_needle
            && !issue.title().to_lowercase().contains(needle)
        {
            return Ok(false);
        }
        if let Some(keys) = &self.keys
            && !keys.contains(issue.key())
        {
            return Ok(false);
        }
        if let Some(parent) = &self.parent
            && !issue.deps().contains(parent, PARENT_CHILD)
        {
            return Ok(false);
        }
        Ok(true)
    }
}

pub(super) fn external_ref(issue: &Issue) -> Result<Option<&str>, Failure> {
    Ok(issue
        .read_field(Field::ExternalRef)?
        .and_then(Value::as_str)
        .filter(|key| !beadroll_core::text::strip(key).is_empty()))
}

pub(super) fn acceptance_candidates(st: &State, scope: Option<&BTreeSet<EventId>>) -> Vec<EventId> {
    st.issues()
        .filter(|issue| {
            scope.is_none_or(|set| set.contains(&issue.uid()))
                && st.needs_acceptance_criteria(issue)
        })
        .map(Issue::uid)
        .collect()
}

pub(super) fn lacks_acceptance(issue: HydratedIssue<'_>) -> bool {
    !issue
        .get(Field::AcceptanceCriteria)
        .is_some_and(Value::truthy)
}

pub(super) fn matching<'s>(st: &'s State, filters: &Filters) -> Result<Vec<&'s Issue>, Failure> {
    if filters.assignee.as_deref().is_some_and(holds_nothing) {
        return Err(Failure::new(Code::Validation, "--assignee needs a name"));
    }
    let statuses = filters.status.as_slice();
    let every_status = statuses.iter().any(|s| s == EVERY_STATUS);
    let parent = match &filters.parent {
        Some(parent) => Some(Target::Id(parent.resolve(st)?.uid())),
        None => None,
    };
    let by_uid = match &filters.id {
        IdFilter::Uids(uids) => {
            let mut seen = HashSet::with_capacity(uids.len());
            let mut found = Vec::with_capacity(uids.len());
            for &uid in uids {
                let issue = resolve_uid(st, uid)?;
                if seen.insert(uid) {
                    found.push(issue);
                }
            }
            Some(found)
        }
        IdFilter::Any | IdFilter::Keys(_) => None,
    };
    let types = (!filters.issue_type.is_empty()).then_some(filters.issue_type.as_slice());
    let labels = (!filters.label.is_empty()).then_some(filters.label.as_slice());
    let label_any = (!filters.label_any.is_empty()).then_some(filters.label_any.as_slice());
    let exclude_labels =
        (!filters.exclude_label.is_empty()).then_some(filters.exclude_label.as_slice());
    let keys = match &filters.id {
        IdFilter::Keys(keys) => Some(keys.iter().map(String::as_str).collect()),
        IdFilter::Any | IdFilter::Uids(_) => None,
    };
    let priority = match &filters.priority {
        Some(priority) => Some(IntegerField::from(parse_priority_arg(priority)?)),
        None => None,
    };
    let max_priority = match &filters.max_priority {
        Some(priority) => Some(IntegerField::from(parse_priority_arg(priority)?)),
        None => None,
    };
    if filters.unmatched {
        return Ok(Vec::new());
    }
    let title_needle = filters
        .title_contains
        .as_ref()
        .filter(|needle| !needle.is_empty())
        .map(|needle| needle.to_lowercase());
    let criteria = Criteria {
        statuses,
        every_status,
        all: filters.all,
        deferred: filters.deferred,
        types,
        labels,
        label_any,
        exclude_labels,
        priority,
        max_priority,
        assignee: filters.assignee.as_deref(),
        title_needle,
        keys,
        parent,
        claim: &filters.claim,
    };
    let mut items = Vec::new();
    match by_uid {
        Some(found) => {
            for issue in found {
                if criteria.matches(issue)? {
                    items.push(issue);
                }
            }
        }
        None => {
            for issue in st.issues() {
                if criteria.matches(issue)? {
                    items.push(issue);
                }
            }
        }
    }
    Ok(items)
}

fn claim_matches(issue: &Issue, filter: &ClaimFilter) -> bool {
    match filter {
        ClaimFilter::Any => true,
        ClaimFilter::Mine(me) => match issue.claim() {
            Some(confirmed) => me.is(&confirmed.owner),
            None => issue.active_holders().any(|h| me.is(h.owner)),
        },
        ClaimFilter::Unclaimed => !issue.is_held(),
    }
}

pub(crate) fn slice_window<T>(items: Vec<T>, offset: &Int, limit: &Int) -> (Vec<T>, usize, i64) {
    let skip = usize::try_from(offset.as_i128().max(0)).unwrap_or(usize::MAX);
    let after_skip: Vec<T> = items.into_iter().skip(skip).collect();
    let (shown, left_out) = first(after_skip, limit);
    let shown_offset = i64::try_from(skip).unwrap_or(i64::MAX);
    (shown, left_out, shown_offset)
}

pub(crate) fn first<T>(items: Vec<T>, limit: &Int) -> (Vec<T>, usize) {
    let limit = limit.as_i128();
    let len = items.len();
    let keep = match limit {
        0 => len,
        ..0 => len.saturating_sub(usize::try_from(limit.unsigned_abs()).unwrap_or(usize::MAX)),
        _ => usize::try_from(limit).map_or(len, |limit| limit.min(len)),
    };
    (items.into_iter().take(keep).collect(), len - keep)
}

pub(crate) fn nothing_ready<'a>(
    st: &State,
    held: &Readiness<'_>,
    contested: &HashSet<EventId>,
    config_excluded: &HashSet<EventId>,
    open: impl Iterator<Item = &'a Issue>,
) -> String {
    let mut blocked = 0_usize;
    let mut claimed = 0_usize;
    let mut in_contested = 0_usize;
    let mut excluded_by_config = 0_usize;
    let mut neither = 0_usize;
    for issue in open {
        let hidden = config_excluded.contains(&issue.uid());
        let waits = held.is_blocked(issue);
        let owned = issue.is_held();
        let in_contested_epic = !hidden
            && !waits
            && !owned
            && contested.contains(&issue.uid())
            && st.is_ready(held, issue);
        blocked += usize::from(waits);
        claimed += usize::from(owned && !hidden);
        in_contested += usize::from(in_contested_epic);
        excluded_by_config += usize::from(hidden);
        neither += usize::from(!waits && !owned && !in_contested_epic && !hidden);
    }
    let reasons = [
        (blocked, "blocked (bead blocked)"),
        (claimed, "held (bead claims)"),
        (in_contested, "in contested epics (--uncontested)"),
        (
            excluded_by_config,
            "excluded by config (--include-excluded)",
        ),
        (neither, "not open or disputed (bead list)"),
    ];
    let reasons: Vec<String> = (reasons.iter())
        .filter(|(count, _)| *count > 0)
        .map(|(count, what)| format!("{count} {what}"))
        .collect();
    if reasons.is_empty() {
        return "Nothing is ready".to_owned();
    }
    format!("Nothing is ready: {}", reasons.join(", "))
}

pub(crate) fn row(st: &State, issue: &Issue) -> Line {
    let row = st.row(issue);
    let mut line = Line::new()
        .with(Tone::of_status(&row.status), row.icon)
        .with(Tone::Plain, " ")
        .with(Tone::Id, row.key)
        .with(Tone::Plain, " ")
        .with(
            Tone::of_priority(&row.priority),
            format!("[P{}]", row.priority),
        )
        .with(Tone::Plain, " ")
        .with(Tone::Dim, format!("[{}]", row.kind))
        .with(Tone::Plain, " - ")
        .with(Tone::Plain, row.title);
    if let Some(who) = row.assignee {
        line.push(Tone::Who, format!(" @{who}"));
    }
    if let Some(branch) = row.branch {
        line.push(Tone::Dim, format!(" ({branch})"));
    }
    if !row.disputed.is_empty() {
        line.push(
            Tone::Warning,
            format!(" ⚠ conflict: {}", row.disputed.join(", ")),
        );
    }
    line
}
