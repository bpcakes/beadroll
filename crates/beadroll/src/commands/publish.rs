use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;

use beadroll_core::event::Field;
use beadroll_core::id::EventId;
use beadroll_core::op::OpName;
use beadroll_core::state::{ClaimEnding, HydratedIssue, State, Target};
use beadroll_store::{Workspace, view_after_write};
use beadroll_sync::{
    ExchangeOutcome, NetworkMode, destination, publish_exchange_at, publish_exchange_to,
};

use super::Failure;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SupersededBy {
    OtherOwnerTakeover,
    SameOwnerTakeover,
    Close,
    Release,
    Reopen,
    Delete,
    Ended,
}

impl SupersededBy {
    pub(crate) fn message(self, op: OpName) -> String {
        let verb = op.as_str();
        match self {
            SupersededBy::OtherOwnerTakeover => format!(
                "another owner took over before this {verb} reached the remote; it is ignored"
            ),
            SupersededBy::SameOwnerTakeover => format!(
                "the claim was taken over before this {verb} reached the remote; it is ignored"
            ),
            SupersededBy::Close => format!(
                "the claim was already closed before this {verb} reached the remote; it is ignored"
            ),
            SupersededBy::Release => format!(
                "the claim was already released before this {verb} reached the remote; it is ignored"
            ),
            SupersededBy::Reopen => format!(
                "the issue was reopened before this {verb} reached the remote; it is ignored"
            ),
            SupersededBy::Delete => format!(
                "the issue was deleted before this {verb} reached the remote; it is ignored"
            ),
            SupersededBy::Ended => {
                format!("the claim ended before this {verb} reached the remote; it is ignored")
            }
        }
    }
}

pub(crate) fn classify_superseded(
    hydrated: HydratedIssue<'_>,
    emitted: EventId,
) -> Option<SupersededBy> {
    let stale = hydrated
        .stale()
        .iter()
        .find(|stale| stale.event == emitted)?;
    let claim_id = stale.claim.as_ref().and_then(Target::id);
    let ended = claim_id.and_then(|id| {
        hydrated
            .claim_history()
            .iter()
            .rev()
            .find(|ended| ended.claim.id == id)
    });
    Some(match ended {
        Some(ended) => match ended.how {
            ClaimEnding::Takeover if ended.ended_by != ended.claim.owner => {
                SupersededBy::OtherOwnerTakeover
            }
            ClaimEnding::Takeover => SupersededBy::SameOwnerTakeover,
            ClaimEnding::Close => SupersededBy::Close,
            ClaimEnding::Release => SupersededBy::Release,
            ClaimEnding::Reopen => SupersededBy::Reopen,
            ClaimEnding::Delete => SupersededBy::Delete,
        },
        None => SupersededBy::Ended,
    })
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct TrackedEmit {
    pub(crate) issue: EventId,
    pub(crate) emitted: EventId,
}

#[derive(Default)]
pub(crate) struct VerifySpec<'a> {
    pub(crate) tracked: &'a [TrackedEmit],
    pub(crate) check_disputed: Option<(Field, &'a [EventId])>,
    pub(crate) hydrate: &'a [EventId],
}

impl VerifySpec<'_> {
    fn has_work(&self) -> bool {
        !self.tracked.is_empty()
            || !self.hydrate.is_empty()
            || self
                .check_disputed
                .is_some_and(|(_, issues)| !issues.is_empty())
    }
}

pub(crate) enum Published<T> {
    Unsent { held: T, warning: Option<String> },
    Exchanged { outcome: ExchangeOutcome },
}

pub(crate) struct VerifiedPublish<T> {
    pub(crate) held: Option<T>,
    pub(crate) outcome: ExchangeOutcome,
    pub(crate) reloaded: Option<State>,
    pub(crate) superseded: HashMap<EventId, SupersededBy>,
    pub(crate) disputed: HashSet<(EventId, Field)>,
}

impl VerifiedPublish<Option<State>> {
    pub(crate) fn state_for(&mut self, ws: &Workspace, uids: &[EventId]) -> Result<State, Failure> {
        match self.reloaded.take() {
            Some(state) => Ok(state),
            None => Ok(view_after_write(ws, self.held.take().flatten(), uids)?),
        }
    }
}

impl<T> VerifiedPublish<T> {
    pub(crate) fn skipped(held: T) -> Self {
        Self {
            held: Some(held),
            outcome: ExchangeOutcome::Skipped,
            reloaded: None,
            superseded: HashMap::new(),
            disputed: HashSet::new(),
        }
    }

    pub(crate) fn warning(&self) -> Option<&str> {
        self.outcome.warning()
    }
}

pub(crate) fn after_releasing<T, R>(held: T, next: impl FnOnce() -> R) -> R {
    drop(held);
    next()
}

pub(crate) fn publish_first<T>(
    ws: &Workspace,
    network: NetworkMode,
    remote: Option<&OsStr>,
    held: T,
) -> Published<T> {
    match destination(ws, network, remote) {
        None => Published::Unsent {
            held,
            warning: None,
        },
        Some(Err(error)) => Published::Unsent {
            held,
            warning: publish_exchange_at(ws, Some(Err(error))).into_warning(),
        },
        Some(Ok(endpoint)) => {
            drop(held);
            Published::Exchanged {
                outcome: publish_exchange_to(ws, &endpoint),
            }
        }
    }
}

pub(crate) trait HeldState {
    fn local_state(&self) -> Option<&State>;
}

impl HeldState for State {
    fn local_state(&self) -> Option<&State> {
        Some(self)
    }
}

impl HeldState for Option<State> {
    fn local_state(&self) -> Option<&State> {
        self.as_ref()
    }
}

impl HeldState for beadroll_sync::Spent {
    fn local_state(&self) -> Option<&State> {
        self.state()
    }
}

pub(crate) fn publish_and_verify<T: HeldState>(
    ws: &Workspace,
    network: NetworkMode,
    remote: Option<&OsStr>,
    held: T,
    spec: &VerifySpec<'_>,
) -> Result<VerifiedPublish<T>, Failure> {
    let (held, outcome) = match publish_first(ws, network, remote, held) {
        Published::Unsent { held, warning } => {
            let outcome = match warning {
                Some(warning) => ExchangeOutcome::Unexchanged { warning },
                None => ExchangeOutcome::Skipped,
            };
            (Some(held), outcome)
        }
        Published::Exchanged { outcome } => (None, outcome),
    };
    if !outcome.merged_remote() {
        let mut superseded = HashMap::new();
        let mut need_local_check = held.is_none() && spec.has_work();
        if !need_local_check && !spec.tracked.is_empty() {
            match held.as_ref().and_then(HeldState::local_state) {
                Some(local) => {
                    for entry in spec.tracked {
                        let Some(issue) = local.issue(entry.issue) else {
                            continue;
                        };
                        match issue.hydrated() {
                            Ok(hydrated) => {
                                if let Some(by) = classify_superseded(hydrated, entry.emitted) {
                                    superseded.insert(entry.issue, by);
                                }
                            }
                            Err(_) if !local.is_done(issue) => {
                                need_local_check = true;
                            }
                            Err(_) => {}
                        }
                    }
                }
                None => {
                    need_local_check = true;
                }
            }
        }
        if !need_local_check {
            return Ok(VerifiedPublish {
                held,
                outcome,
                reloaded: None,
                superseded,
                disputed: HashSet::new(),
            });
        }
        return reload_and_verify(ws, held, outcome, spec);
    }
    reload_and_verify(ws, held, outcome, spec)
}

fn reload_and_verify<T>(
    ws: &Workspace,
    held: Option<T>,
    outcome: ExchangeOutcome,
    spec: &VerifySpec<'_>,
) -> Result<VerifiedPublish<T>, Failure> {
    let mut need: Vec<EventId> = Vec::with_capacity(spec.tracked.len() + spec.hydrate.len());
    let mut seen = HashSet::new();
    for uid in spec
        .tracked
        .iter()
        .map(|entry| entry.issue)
        .chain(spec.hydrate.iter().copied())
    {
        if seen.insert(uid) {
            need.push(uid);
        }
    }
    let st = after_releasing(held, || view_after_write(ws, None, &need))?;
    let mut superseded = HashMap::new();
    for entry in spec.tracked {
        if let Some(issue) = st.issue(entry.issue)
            && let Some(by) = classify_superseded(issue.hydrated()?, entry.emitted)
        {
            superseded.insert(entry.issue, by);
        }
    }
    let mut disputed = HashSet::new();
    if let Some((field, changed)) = spec.check_disputed {
        for &uid in changed {
            if !superseded.contains_key(&uid)
                && let Some(issue) = st.issue(uid)
                && st.disputed(issue, field)
            {
                disputed.insert((uid, field));
            }
        }
    }
    Ok(VerifiedPublish {
        held: None,
        outcome,
        reloaded: Some(st),
        superseded,
        disputed,
    })
}

#[cfg(test)]
mod tests;
