use std::collections::HashSet;
use std::ffi::OsStr;

use beadroll_core::event::Field;
use beadroll_core::id::EventId;
use beadroll_core::state::State;
use beadroll_store::{Workspace, view_selecting};
use beadroll_sync::{
    ExchangeOutcome, NetworkMode, destination, publish_exchange_at, publish_exchange_to,
};

use super::Failure;

#[derive(Clone, Copy, Debug)]
pub(crate) struct TrackedEmit {
    pub(crate) issue: EventId,
    pub(crate) emitted: EventId,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct DisputedCheck {
    pub(crate) issue: EventId,
    pub(crate) field: Field,
}

#[derive(Default)]
pub(crate) struct VerifySpec {
    pub(crate) tracked: Vec<TrackedEmit>,
    pub(crate) check_disputed: Vec<DisputedCheck>,
    pub(crate) hydrate: Vec<EventId>,
}

pub(crate) enum Published<T> {
    Unsent { held: T, warning: Option<String> },
    Exchanged { outcome: ExchangeOutcome },
}

pub(crate) struct VerifiedPublish<T> {
    pub(crate) held: Option<T>,
    pub(crate) outcome: ExchangeOutcome,
    pub(crate) reloaded: Option<State>,
    pub(crate) superseded: HashSet<EventId>,
    pub(crate) disputed: HashSet<(EventId, Field)>,
}

impl<T> VerifiedPublish<T> {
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
    spec: &VerifySpec,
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
        let mut superseded = HashSet::new();
        let has_work =
            !spec.tracked.is_empty() || !spec.check_disputed.is_empty() || !spec.hydrate.is_empty();
        let mut need_local_check = held.is_none() && has_work;
        if !need_local_check && !spec.tracked.is_empty() {
            match held.as_ref().and_then(HeldState::local_state) {
                Some(local) => {
                    for entry in &spec.tracked {
                        let Some(issue) = local.issue(entry.issue) else {
                            continue;
                        };
                        match issue.hydrated() {
                            Ok(hydrated) => {
                                if hydrated.is_stale(entry.emitted) {
                                    superseded.insert(entry.issue);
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
    spec: &VerifySpec,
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
    let (st, ()) = after_releasing(held, || {
        view_selecting(ws, |_| Ok::<_, Failure>(((), need.clone())))
    })?;
    let mut superseded = HashSet::new();
    for entry in &spec.tracked {
        if let Some(issue) = st.issue(entry.issue)
            && issue.hydrated()?.is_stale(entry.emitted)
        {
            superseded.insert(entry.issue);
        }
    }
    let mut disputed = HashSet::new();
    for check in &spec.check_disputed {
        if !superseded.contains(&check.issue)
            && let Some(issue) = st.issue(check.issue)
            && st.disputed(issue, check.field)
        {
            disputed.insert((check.issue, check.field));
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
