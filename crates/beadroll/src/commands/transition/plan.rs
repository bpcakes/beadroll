use std::ffi::OsString;

use beadroll_core::code::Code;
use beadroll_core::event::status;
use beadroll_core::id::EventId;
use beadroll_core::json::Object;
use beadroll_core::state::{Issue, State};

use super::{Failure, IssueRef, Lookup, Payload, TransitionArgs, already};
use crate::commands::edge_data;

pub(crate) enum CloseLink {
    DuplicateOf(OsString),
    SupersededBy(OsString),
}

pub(super) struct Plan {
    pub(super) issues: Vec<EventId>,
    pub(super) left: Vec<EventId>,
    pub(super) unknown: Option<Failure>,
    pub(super) link: Option<PlannedLink>,
}

pub(super) struct PlannedLink {
    pub(super) other: EventId,
    pub(super) from: EventId,
    pub(super) to: EventId,
    pub(super) kind: &'static str,
    reason: OsString,
}

impl PlannedLink {
    pub(super) fn data(&self) -> Object {
        edge_data(self.to, self.kind)
    }
}

impl CloseLink {
    fn resolve(&self, st: &State, closing: &Issue, lookup: Lookup) -> Result<PlannedLink, Failure> {
        let raw = match self {
            Self::DuplicateOf(id) | Self::SupersededBy(id) => id,
        };
        let other = lookup.parse(raw)?.resolve(st)?;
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
        let (from, to, kind, reason) = match self {
            Self::DuplicateOf(_) => (closing, other, "duplicates", "Duplicate of"),
            Self::SupersededBy(_) => (other, closing, "supersedes", "Superseded by"),
        };
        Ok(PlannedLink {
            other: other.uid(),
            from: from.uid(),
            to: to.uid(),
            kind,
            reason: format!("{reason} {}", other.key()).into(),
        })
    }
}

impl Plan {
    pub(super) fn ending(&self, args: &TransitionArgs, claim: Option<EventId>) -> Payload {
        let reason = args
            .reason
            .as_deref()
            .or_else(|| self.link.as_ref().map(|link| link.reason.as_os_str()));
        Payload::ending(reason, claim)
    }
}

pub(super) fn plan(
    st: &State,
    targets: &[IssueRef],
    args: &TransitionArgs,
) -> Result<Plan, Failure> {
    let mut plan = Plan {
        issues: Vec::new(),
        left: Vec::new(),
        unknown: None,
        link: None,
    };
    if let Some(link) = &args.link {
        let [target] = targets else {
            return Err(Failure::new(Code::Usage, "name one issue to close"));
        };
        let closing = target.resolve(st)?;
        plan.issues.push(closing.uid());
        let edge = link.resolve(st, closing, args.lookup)?;
        if !already(st, closing, status::CLOSED) {
            plan.link = Some(edge);
        }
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
