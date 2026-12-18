use std::collections::HashSet;

use super::activity::Activity;
use super::{ApplyStep, Names, StepObserver, apply_one, finish, finish_some};
use crate::id::EventId;
use crate::journal::Rest;
use crate::state::{Integrity, KeySpace, Knowledge, State};

pub(crate) struct Batch {
    state: State,
}

impl Batch {
    pub(crate) fn new(state: State) -> Self {
        Self { state }
    }

    pub(crate) fn apply(
        &mut self,
        knowledge: &Knowledge,
        at: usize,
        event: &Rest,
        inert: Option<&String>,
        superseded: &HashSet<EventId>,
        names: &Names,
    ) -> Result<(), KeySpace> {
        self.apply_observed(
            ApplyStep {
                k: knowledge,
                at,
                event,
                inert,
                superseded,
                reclaims: None,
                names,
            },
            &mut (),
            &mut Activity::default(),
        )
    }

    pub(super) fn apply_observed<'k, O: StepObserver>(
        &mut self,
        step: ApplyStep<'k, '_>,
        observer: &mut O,
        activity: &mut Activity<'k>,
    ) -> Result<(), KeySpace> {
        apply_one(&mut self.state, activity, step, observer)
    }

    pub(super) fn install(&mut self, mut state: State) {
        state.integrity = std::mem::take(&mut self.state.integrity);
        state.pending = std::mem::take(&mut self.state.pending);
        state.placed_heads = std::mem::take(&mut self.state.placed_heads);
        self.state = state;
    }

    pub(super) fn integrity(&self) -> &[Integrity] {
        &self.state.integrity
    }

    pub(crate) fn finish(mut self, knowledge: Knowledge) -> State {
        self.state.knowledge = knowledge;
        finish(&mut self.state);
        self.state
    }

    pub(crate) fn finish_some(mut self, knowledge: Knowledge, doing: &[Box<Rest>]) -> State {
        self.state.knowledge = knowledge;
        finish_some(&mut self.state, doing);
        self.state
    }
}
