use std::ops::Deref;

use crate::code::Code;
use crate::id::EventId;
use crate::json::Object;

use super::State;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KnowledgeScope {
    Full,
    Retained,
    Summary,
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("issue {issue} has texts that have not been loaded")]
pub struct MissingTexts {
    pub issue: EventId,
}

impl MissingTexts {
    pub fn code(&self) -> Code {
        Code::Validation
    }
}

/// ```compile_fail,E0624
/// use beadroll_core::state::State;
/// fn export_partial(state: &State) { state.export_records(); }
/// ```
#[derive(Clone, Copy, Debug)]
pub struct HydratedState<'a>(&'a State);

impl<'a> HydratedState<'a> {
    pub(crate) fn replayed(state: &'a State) -> Self {
        Self(state)
    }

    pub fn export_records(self) -> Vec<Object> {
        self.0.export_records()
    }
}

impl Deref for HydratedState<'_> {
    type Target = State;

    fn deref(&self) -> &State {
        self.0
    }
}

/// ```compile_fail,E0624
/// use beadroll_core::{state::State, id::EventId};
/// fn ancestry(state: &State, a: EventId, b: EventId) { state.saw(a, b); }
/// ```
#[derive(Clone, Copy, Debug)]
pub struct FullKnowledge<'a>(&'a State);

impl<'a> FullKnowledge<'a> {
    pub(crate) fn replayed(state: &'a State) -> Self {
        Self(state)
    }

    pub fn holds(self, event: EventId) -> bool {
        self.0.holds(event)
    }

    pub fn events(self) -> impl Iterator<Item = EventId> + 'a {
        self.0.events()
    }

    pub fn saw(self, event: EventId, other: EventId) -> bool {
        self.0.saw(event, other)
    }

    pub fn who(self, event: EventId) -> String {
        self.0.who(event)
    }
}

impl State {
    pub fn knowledge_scope(&self) -> KnowledgeScope {
        self.knowledge_scope
    }

    pub fn full_knowledge(&self) -> Option<FullKnowledge<'_>> {
        (self.knowledge_scope == KnowledgeScope::Full).then_some(FullKnowledge(self))
    }

    pub fn hydrated(&self) -> Result<HydratedState<'_>, MissingTexts> {
        match self.issues().find(|issue| !issue.texts().here()) {
            Some(issue) => Err(MissingTexts { issue: issue.uid() }),
            None => Ok(HydratedState(self)),
        }
    }
}
