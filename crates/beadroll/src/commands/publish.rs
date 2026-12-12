use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;

use beadroll_core::event::Field;
use beadroll_core::id::EventId;
use beadroll_core::op::OpName;
use beadroll_core::state::{ClaimEnding, HydratedIssue, Issue, MissingTexts, State, Target};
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

pub(crate) fn stale_note(key: &str, reason: &str) -> String {
    format!("! {key}: {reason} (see `bead show`, under stale)")
}

pub(crate) fn status_conflict_note(key: &str) -> String {
    format!("! {key}: status has a concurrent conflict after sync; run `bead conflicts`")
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
    fn check_held(&self, held: Option<&impl HeldState>) -> Option<Verification> {
        if held.is_none() && self.has_work() {
            return None;
        }
        let mut checks = Verification::default();
        let local = held.and_then(HeldState::local_state);
        for entry in self.tracked {
            let st = local?;
            if let Some(issue) = st.issue(entry.issue)
                && checks.check_event(issue, entry.emitted).is_err()
                && !st.is_done(issue)
            {
                return None;
            }
        }
        Some(checks)
    }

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

#[derive(Default)]
pub(crate) struct Verification {
    pub(crate) superseded: HashMap<EventId, SupersededBy>,
    pub(crate) disputed: HashSet<(EventId, Field)>,
}

impl Verification {
    pub(crate) fn check_event(
        &mut self,
        issue: &Issue,
        emitted: EventId,
    ) -> Result<(), MissingTexts> {
        if let Some(by) = classify_superseded(issue.hydrated()?, emitted) {
            self.superseded.insert(issue.uid(), by);
        }
        Ok(())
    }

    pub(crate) fn check_field(&mut self, st: &State, issue: &Issue, field: Field) {
        if !self.superseded.contains_key(&issue.uid()) && st.disputed(issue, field) {
            self.disputed.insert((issue.uid(), field));
        }
    }
}

pub(crate) struct VerifiedPublish<T> {
    pub(crate) held: Option<T>,
    pub(crate) outcome: ExchangeOutcome,
    pub(crate) reloaded: Option<State>,
    pub(crate) checks: Verification,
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
            checks: Verification::default(),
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
    if !outcome.merged_remote()
        && let Some(checks) = spec.check_held(held.as_ref())
    {
        return Ok(VerifiedPublish {
            held,
            outcome,
            reloaded: None,
            checks,
        });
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
    let mut checks = Verification::default();
    for entry in spec.tracked {
        if let Some(issue) = st.issue(entry.issue) {
            checks.check_event(issue, entry.emitted)?;
        }
    }
    if let Some((field, changed)) = spec.check_disputed {
        for &uid in changed {
            if let Some(issue) = st.issue(uid) {
                checks.check_field(&st, issue, field);
            }
        }
    }
    Ok(VerifiedPublish {
        held: None,
        outcome,
        reloaded: Some(st),
        checks,
    })
}

#[cfg(test)]
mod tests;
