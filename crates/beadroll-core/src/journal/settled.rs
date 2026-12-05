use indexmap::IndexMap;

use super::{Event, Journal, Problem};
use crate::id::EventId;

#[derive(Clone, Copy, Debug)]
pub struct SettledJournal<'a>(&'a Journal);

impl<'a> SettledJournal<'a> {
    pub(crate) fn new(journal: &'a Journal) -> Self {
        Self(journal)
    }

    pub fn events(self) -> &'a IndexMap<EventId, Event> {
        self.0.events()
    }

    pub fn event(self, id: EventId) -> Option<&'a Event> {
        self.0.event(id)
    }

    pub fn order(self) -> &'a IndexMap<String, Vec<EventId>> {
        self.0.order()
    }

    pub fn quarantined(self) -> &'a IndexMap<EventId, Vec<Event>> {
        self.0.quarantined()
    }

    pub fn invalid(self) -> &'a [Problem] {
        &self.0.invalid
    }

    pub fn frontier(self) -> Vec<EventId> {
        self.0.frontier()
    }
}
