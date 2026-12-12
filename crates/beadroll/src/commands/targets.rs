use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStrExt as _;

use beadroll_core::code::Code;
use beadroll_core::id::EventId;
use beadroll_core::op::OpName;
use beadroll_core::replay::replay;
use beadroll_core::state::{Issue, State};
use beadroll_core::text::{repr_bytes, repr_str};
use beadroll_store::{ViewError, Workspace, load_journal, view_selecting};
use beadroll_sync::{AttemptEvent, Coordinated};

use super::{Failure, UnresolvedKind, issue_not_found, resolve_arg};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Lookup {
    #[default]
    Key,
    Uid,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum IssueRef {
    Key(OsString),
    Uid(EventId),
}

pub(crate) fn parse_uid_os(raw: &OsStr) -> Option<EventId> {
    let text = raw.to_str()?;
    if !text.is_ascii() || text.len() != 36 {
        return None;
    }
    EventId::parse(&text.to_ascii_lowercase())
}

pub(crate) fn parse_uid_arg(raw: &OsStr) -> Result<EventId, Failure> {
    if let Some(uid) = parse_uid_os(raw) {
        return Ok(uid);
    }
    let shown = match raw.to_str() {
        Some(text) => repr_str(text),
        None => repr_bytes(raw.as_bytes()),
    };
    Err(Failure::new(
        Code::Validation,
        format!("invalid UID {shown}: expected a hyphenated UUID (8-4-4-4-12 hex)"),
    ))
}

impl Lookup {
    pub(crate) fn parse(self, raw: &OsStr) -> Result<IssueRef, Failure> {
        match self {
            Lookup::Key => Ok(IssueRef::Key(raw.to_os_string())),
            Lookup::Uid => Ok(IssueRef::Uid(parse_uid_arg(raw)?)),
        }
    }

    pub(crate) fn parse_all(self, raw: &[OsString]) -> Result<Vec<IssueRef>, Failure> {
        raw.iter().map(|item| self.parse(item)).collect()
    }

    pub(crate) fn parse_optional(self, raw: Option<&OsStr>) -> Result<Option<IssueRef>, Failure> {
        raw.map(|value| self.parse(value)).transpose()
    }

    pub(crate) fn parse_non_empty(self, raw: Option<&OsStr>) -> Result<Option<IssueRef>, Failure> {
        raw.filter(|value| !value.is_empty())
            .map(|value| self.parse(value))
            .transpose()
    }
}

impl IssueRef {
    pub(crate) fn resolve<'s>(&self, st: &'s State) -> Result<&'s Issue, Failure> {
        match self {
            IssueRef::Key(key) => resolve_arg(st, key),
            IssueRef::Uid(uid) => st
                .issue(*uid)
                .ok_or_else(|| issue_not_found(uid.to_string().as_bytes())),
        }
    }

    pub(crate) fn resolve_all<'s>(
        targets: &[Self],
        st: &'s State,
    ) -> Result<Vec<&'s Issue>, Failure> {
        targets.iter().map(|target| target.resolve(st)).collect()
    }

    pub(crate) fn resolve_uids(targets: &[Self], st: &State) -> Result<Vec<EventId>, Failure> {
        targets
            .iter()
            .map(|target| target.resolve(st).map(Issue::uid))
            .collect()
    }

    pub(crate) fn from_uids(uids: &[EventId]) -> Vec<IssueRef> {
        uids.iter().copied().map(IssueRef::Uid).collect()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AnswerPolicy<'a> {
    Claim,
    ClaimNext,
    Release,
    Update(&'a [OpName]),
}

impl<'a> AnswerPolicy<'a> {
    fn allows(self, op: OpName) -> bool {
        match self {
            Self::Claim | Self::ClaimNext => op == OpName::Claim,
            Self::Release => op == OpName::Release,
            Self::Update(_) => matches!(
                op,
                OpName::Claim
                    | OpName::Set
                    | OpName::Close
                    | OpName::Reopen
                    | OpName::LabelAdd
                    | OpName::LabelRemove
                    | OpName::LabelSet
                    | OpName::DepAdd
                    | OpName::DepRemove
            ),
        }
    }

    fn required_ops(self) -> &'a [OpName] {
        match self {
            Self::Claim => &[],
            Self::ClaimNext => &[OpName::Claim],
            Self::Release => &[OpName::Release],
            Self::Update(ops) => ops,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum EventFilter {
    Claim,
    Other,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TargetOrder {
    Exact,
    Unordered,
}

struct AcceptedIssues<'a> {
    events: &'a [AttemptEvent],
    ordered: Vec<EventId>,
    set: HashSet<EventId>,
    order: TargetOrder,
}

fn distinct_issues(
    events: &[AttemptEvent],
    filter: EventFilter,
) -> (Vec<EventId>, HashSet<EventId>) {
    let mut issues = Vec::new();
    let mut seen = HashSet::new();
    for event in events {
        let keep = match filter {
            EventFilter::Claim => event.op == OpName::Claim,
            EventFilter::Other => event.op != OpName::Claim,
        };
        if keep && seen.insert(event.issue) {
            issues.push(event.issue);
        }
    }
    (issues, seen)
}

fn accepted_issues(events: &[AttemptEvent]) -> AcceptedIssues<'_> {
    let (edits, edits_set) = distinct_issues(events, EventFilter::Other);
    let (claims, claims_set) = distinct_issues(events, EventFilter::Claim);
    if !edits.is_empty() && claims.iter().all(|uid| edits_set.contains(uid)) {
        return AcceptedIssues {
            events,
            ordered: edits,
            set: edits_set,
            order: TargetOrder::Exact,
        };
    }
    if edits.iter().all(|uid| claims_set.contains(uid)) {
        return AcceptedIssues {
            events,
            ordered: claims,
            set: claims_set,
            order: TargetOrder::Exact,
        };
    }
    let mut combined = claims;
    let mut combined_set = claims_set;
    for uid in edits {
        if combined_set.insert(uid) {
            combined.push(uid);
        }
    }
    AcceptedIssues {
        events,
        ordered: combined,
        set: combined_set,
        order: TargetOrder::Unordered,
    }
}

fn state_before_attempt(ws: &Workspace, event: EventId) -> Result<Option<State>, Failure> {
    let journal = load_journal(ws)?;
    let Some(past) = journal.causal_past_of(event) else {
        return Ok(None);
    };
    Ok(Some(replay(past).map_err(ViewError::from)?))
}

fn unresolved_targets() -> Failure {
    Failure::unresolved(
        UnresolvedKind::TargetsMismatch,
        "the ownership change went through, but its targets can no longer be matched to those \
         keys after renumbering; `bead claims` lists what you hold",
    )
}

fn unresolved_attempt_targets() -> Failure {
    Failure::unresolved(
        UnresolvedKind::TargetsMismatch,
        "the ownership change went through, but the accepted attempt does not match the \
         requested targets; `bead claims` lists what you hold",
    )
    .with_hint("run `bead claims` to see what you hold and inspect the accepted attempt file")
}

pub(crate) fn unresolved_claim_next() -> Failure {
    Failure::unresolved(
        UnresolvedKind::TargetsMismatch,
        "claim --next went through, but which issue it claimed cannot be read here; \
         bead claims lists what you hold",
    )
    .with_hint("run `bead claims` to see which issue you hold")
}

pub(crate) fn recognized_claim_next(events: &[AttemptEvent]) -> Result<EventId, Failure> {
    match events {
        [only] if AnswerPolicy::ClaimNext.allows(only.op) => Ok(only.issue),
        _ => Err(unresolved_claim_next()),
    }
}

pub(crate) enum AnswerTargets<'a> {
    Built(&'a [EventId]),
    Recognized(&'a [AttemptEvent]),
}

impl<'a> AnswerTargets<'a> {
    pub(crate) fn from_coordinated<T>(
        done: &'a Coordinated<T>,
        issues: impl FnOnce(&'a T) -> &'a [EventId],
    ) -> Self {
        match done {
            Coordinated::Built { answer, .. } | Coordinated::Confirmed { answer, .. } => {
                Self::Built(issues(answer))
            }
            Coordinated::Recognized(accepted) => Self::Recognized(accepted.events()),
        }
    }

    pub(crate) fn resolve(
        &self,
        ws: &Workspace,
        st: &State,
        targets: &[IssueRef],
        policy: AnswerPolicy<'_>,
    ) -> Result<Vec<EventId>, Failure> {
        match self {
            Self::Built(uids) => Ok(uids.to_vec()),
            Self::Recognized(events) => recognized_targets(st, events, targets, policy, |event| {
                state_before_attempt(ws, event)
            }),
        }
    }

    pub(crate) fn view(
        self,
        ws: &Workspace,
        targets: &[IssueRef],
        policy: AnswerPolicy<'_>,
        mut extra_uids: impl FnMut(&State, &[EventId]) -> Vec<EventId>,
    ) -> Result<(Vec<IssueRef>, State), Failure> {
        let (st, after) = view_selecting(ws, |outline| {
            let uids = self.resolve(ws, outline, targets, policy)?;
            let after = IssueRef::from_uids(&uids);
            let extra = extra_uids(outline, &uids);
            let mut hydrate = uids;
            hydrate.extend(extra);
            Ok::<_, Failure>((after, hydrate))
        })?;
        Ok((after, st))
    }
}

fn check_pinned(
    pinned: &[EventId],
    accepted: &AcceptedIssues<'_>,
    policy: AnswerPolicy<'_>,
) -> bool {
    let mut seen_uids = HashSet::with_capacity(pinned.len());
    let mut found_accepted = Vec::with_capacity(accepted.ordered.len());
    for &uid in pinned {
        if accepted.set.contains(&uid) && seen_uids.insert(uid) {
            found_accepted.push(uid);
        }
    }
    if found_accepted.len() != accepted.ordered.len() {
        return false;
    }
    if accepted.order == TargetOrder::Exact && found_accepted != accepted.ordered {
        return false;
    }
    let required = policy.required_ops();
    if required.is_empty() {
        return true;
    }
    let mut counts: HashMap<(EventId, OpName), usize> =
        HashMap::with_capacity(accepted.events.len());
    for event in accepted.events {
        *counts.entry((event.issue, event.op)).or_default() += 1;
    }
    let mut needed: HashMap<OpName, usize> = HashMap::with_capacity(required.len());
    for &op in required {
        *needed.entry(op).or_default() += 1;
    }
    let mut checked = HashSet::with_capacity(pinned.len());
    for &uid in pinned {
        if !checked.insert(uid) {
            continue;
        }
        for (&op, &min_count) in &needed {
            if counts.get(&(uid, op)).copied().unwrap_or(0) < min_count {
                return false;
            }
        }
    }
    true
}

fn resolve_in_state(
    st: &State,
    unique: &[&IssueRef],
    accepted: &AcceptedIssues<'_>,
    policy: AnswerPolicy<'_>,
) -> Option<Vec<EventId>> {
    let mut pinned = Vec::with_capacity(unique.len());
    for target in unique {
        pinned.push(target.resolve(st).ok()?.uid());
    }
    check_pinned(&pinned, accepted, policy).then_some(pinned)
}

fn resolve_key_targets(
    st: &State,
    first_event: EventId,
    unique: &[&IssueRef],
    accepted: &AcceptedIssues<'_>,
    policy: AnswerPolicy<'_>,
    attempt_state: impl FnOnce(EventId) -> Result<Option<State>, Failure>,
) -> Result<Vec<EventId>, Failure> {
    let Some(at_attempt) = attempt_state(first_event)? else {
        return Err(unresolved_targets());
    };
    let Some(pinned) = resolve_in_state(&at_attempt, unique, accepted, policy) else {
        return Err(unresolved_targets());
    };
    if pinned.iter().any(|&uid| st.issue(uid).is_none()) {
        return Err(unresolved_targets());
    }
    Ok(pinned)
}

fn recognized_targets(
    st: &State,
    events: &[AttemptEvent],
    targets: &[IssueRef],
    policy: AnswerPolicy<'_>,
    attempt_state: impl FnOnce(EventId) -> Result<Option<State>, Failure>,
) -> Result<Vec<EventId>, Failure> {
    let all_uids: Option<Vec<EventId>> = targets
        .iter()
        .map(|target| match target {
            IssueRef::Uid(uid) => Some(*uid),
            IssueRef::Key(_) => None,
        })
        .collect();
    let mismatch = || {
        if all_uids.is_some() {
            unresolved_attempt_targets()
        } else {
            unresolved_targets()
        }
    };
    let Some(first) = events.first() else {
        return Err(mismatch());
    };
    if events.iter().any(|event| !policy.allows(event.op)) {
        return Err(mismatch());
    }
    let accepted = accepted_issues(events);
    if accepted.ordered.is_empty() {
        return Err(mismatch());
    }
    if let Some(uids) = all_uids {
        return if check_pinned(&uids, &accepted, policy) {
            Ok(uids)
        } else {
            Err(unresolved_attempt_targets())
        };
    }
    let mut unique: Vec<&IssueRef> = Vec::with_capacity(targets.len());
    let mut positions: HashMap<&IssueRef, usize> = HashMap::with_capacity(targets.len());
    for target in targets {
        if !positions.contains_key(target) {
            positions.insert(target, unique.len());
            unique.push(target);
        }
    }
    let pinned = resolve_key_targets(st, first.id, &unique, &accepted, policy, attempt_state)?;
    targets
        .iter()
        .map(|target| {
            positions
                .get(target)
                .and_then(|&index| pinned.get(index))
                .copied()
                .ok_or_else(unresolved_targets)
        })
        .collect()
}

#[cfg(test)]
mod tests;
