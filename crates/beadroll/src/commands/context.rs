use beadroll_core::id::EventId;
use beadroll_core::state::State;
use beadroll_store::{Actor, Workspace, view_issues, view_outline, view_selecting};

use super::{Failure, IssueRef, need_tracker};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OutputMode {
    Human,
    Json,
}

pub(crate) struct Context<'a> {
    pub(crate) output: OutputMode,
    pub(crate) ws: &'a Workspace,
    pub(crate) actor: &'a Actor,
}

impl<'a> Context<'a> {
    pub(crate) fn new(ws: &'a Workspace, actor: &'a Actor, output: OutputMode) -> Self {
        Self { ws, actor, output }
    }

    pub(super) fn tracker_outline(&self) -> Result<State, Failure> {
        let st = view_outline(self.ws)?;
        need_tracker(&st)?;
        Ok(st)
    }

    pub(super) fn select_issue(
        &self,
        target: &IssueRef,
        hydrate: impl Fn(&State, EventId) -> Vec<EventId>,
    ) -> Result<(State, EventId), Failure> {
        view_selecting(self.ws, |outline| {
            need_tracker(outline)?;
            let uid = target.resolve(outline)?.uid();
            Ok((uid, hydrate(outline, uid)))
        })
    }

    pub(super) fn select_issues(
        &self,
        select: impl Fn(&State) -> Result<Vec<EventId>, Failure>,
    ) -> Result<(State, Vec<EventId>), Failure> {
        view_issues(self.ws, |state| {
            need_tracker(state)?;
            select(state)
        })
    }
}
