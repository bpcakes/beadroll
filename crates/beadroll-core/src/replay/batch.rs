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

    pub(super) fn install(&mut self, state: State) {
        let State {
            knowledge: _,
            knowledge_scope: _,
            prefix,
            name,
            issues,
            by_key,
            renames,
            integrity: _,
            pending: _,
            placed_heads: _,
            orphans: _,
            unapplied,
            comment_count,
            last_by_thread,
            last_by_owner,
            children: _,
            awaiting: _,
            runs,
            texts_file: _,
            unconfirmed_issues: _,
        } = state;
        self.state.prefix = prefix;
        self.state.name = name;
        self.state.issues = issues;
        self.state.unapplied.extend(unapplied);
        self.state.by_key = by_key;
        self.state.renames = renames;
        self.state.comment_count = comment_count;
        self.state.last_by_thread = last_by_thread;
        self.state.last_by_owner = last_by_owner;
        self.state.runs = runs;
    }

    pub(super) fn integrity(&self) -> &[Integrity] {
        &self.state.integrity
    }

    pub(crate) fn finish(mut self, knowledge: Knowledge) -> State {
        self.state.knowledge = knowledge;
        self.state.unapplied.extend(&self.state.pending);
        finish(&mut self.state);
        self.state
    }

    pub(crate) fn finish_some(mut self, knowledge: Knowledge, doing: &[Box<Rest>]) -> State {
        self.state.knowledge = knowledge;
        finish_some(&mut self.state, doing);
        self.state
    }
}
