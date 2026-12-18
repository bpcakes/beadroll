use std::collections::HashSet;
use std::ffi::OsString;

use beadroll_core::code::Code;
use beadroll_core::event::status;
use beadroll_core::id::EventId;
use beadroll_core::json::Object;
use beadroll_core::state::{Issue, State, Target};

use super::{Failure, IssueRef, Lookup, Payload, Retryability, TransitionArgs, already};
use crate::commands::{edge_data, holds_nothing};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LinkKind {
    Duplicate,
    Supersede,
}

pub(crate) struct CloseLink {
    pub(crate) kind: LinkKind,
    pub(crate) target: OsString,
}

impl CloseLink {
    pub(super) fn parse(&self, lookup: Lookup) -> Result<ParsedLink, Failure> {
        Ok(ParsedLink {
            kind: self.kind,
            target: lookup.parse(&self.target)?,
        })
    }
}

pub(super) struct ParsedLink {
    kind: LinkKind,
    target: IssueRef,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum LinkWrite {
    Emit,
    AlreadyLinked,
}

pub(super) struct Plan {
    pub(super) issues: Vec<EventId>,
    pub(super) left: Vec<EventId>,
    pub(super) unknown: Option<Failure>,
    pub(super) link: Option<PlannedLink>,
}

pub(super) struct PlannedLink {
    pub(super) from: EventId,
    pub(super) to: EventId,
    pub(super) kind: &'static str,
    pub(super) emit: LinkWrite,
    reason: OsString,
}

impl PlannedLink {
    pub(super) fn data(&self) -> Object {
        edge_data(self.to, self.kind)
    }
}

impl ParsedLink {
    fn resolve(&self, st: &State, closing: &Issue) -> Result<PlannedLink, Failure> {
        let other = self.target.resolve(st)?;
        if closing.uid() == other.uid() {
            return Err(Failure::new(
                Code::Validation,
                "cannot link an issue to itself",
            ));
        }
        for issue in [closing, other] {
            if issue.status() == status::TOMBSTONE {
                return Err(Failure::new(
                    Code::Validation,
                    format!("{} is deleted", issue.key()),
                ));
            }
        }
        let (from, to, kind, reason) = match self.kind {
            LinkKind::Duplicate => (closing, other, "duplicates", "Duplicate of"),
            LinkKind::Supersede => (other, closing, "supersedes", "Superseded by"),
        };
        let emit = if from.deps().contains(&Target::Id(to.uid()), kind) {
            LinkWrite::AlreadyLinked
        } else {
            if reaches_by_kind(st, to.uid(), from.uid(), kind) {
                return Err(Failure::new(
                    Code::Cycle,
                    format!(
                        "linking {} {kind} {} would create a cycle",
                        from.key(),
                        to.key()
                    ),
                )
                .with_retryable(Retryability::NotRetryable));
            }
            LinkWrite::Emit
        };
        Ok(PlannedLink {
            from: from.uid(),
            to: to.uid(),
            kind,
            emit,
            reason: format!("{reason} {}", other.key()).into(),
        })
    }
}

impl Plan {
    pub(super) fn ending(&self, args: &TransitionArgs, claim: Option<EventId>) -> Payload {
        let reason = match &self.link {
            Some(link) => args
                .reason
                .as_deref()
                .filter(|reason| !holds_nothing(reason))
                .or(Some(link.reason.as_os_str())),
            None => args.reason.as_deref(),
        };
        Payload::ending(reason, claim)
    }
}

fn reaches_by_kind(st: &State, start: EventId, target: EventId, kind: &str) -> bool {
    let mut seen = HashSet::new();
    let mut stack = vec![start];
    while let Some(uid) = stack.pop() {
        if !seen.insert(uid) {
            continue;
        }
        let Some(issue) = st.issue(uid) else {
            continue;
        };
        for edge in issue.deps().keys() {
            if edge.kind() != kind {
                continue;
            }
            let Some(next) = edge.to().id() else {
                continue;
            };
            if next == target {
                return true;
            }
            stack.push(next);
        }
    }
    false
}

pub(super) fn plan(
    st: &State,
    targets: &[IssueRef],
    link: Option<&ParsedLink>,
    args: &TransitionArgs,
) -> Result<Plan, Failure> {
    let mut plan = Plan {
        issues: Vec::new(),
        left: Vec::new(),
        unknown: None,
        link: None,
    };
    if let Some(link) = link {
        let [target] = targets else {
            return Err(Failure::new(Code::Usage, "name one issue to close"));
        };
        let closing = target.resolve(st)?;
        plan.issues.push(closing.uid());
        plan.link = Some(link.resolve(st, closing)?);
        return Ok(plan);
    }
    if !args.recursive {
        for target in targets {
            match target.resolve(st) {
                Ok(issue) => plan.issues.push(issue.uid()),
                Err(unknown) => {
                    plan.unknown = Some(unknown);
                    break;
                }
            }
        }
        return Ok(plan);
    }
    let named = IssueRef::resolve_uids(targets, st)?;
    for uid in st.subtrees_leaf_up(&named) {
        let beneath = !named.contains(&uid);
        let done = st.issue(uid).is_none_or(|issue| {
            issue.status() == status::TOMBSTONE || already(st, issue, status::CLOSED)
        });
        if beneath && done {
            plan.left.push(uid);
        } else {
            plan.issues.push(uid);
        }
    }
    Ok(plan)
}
