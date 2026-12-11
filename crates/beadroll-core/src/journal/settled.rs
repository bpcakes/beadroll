use std::collections::BTreeSet;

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

    /// Admitted source records, including the original contents behind replay placeholders.
    pub fn records(self) -> impl Iterator<Item = &'a Event> {
        self.0.raw.iter()
    }

    pub fn unplaced_event(self, id: EventId) -> Option<&'a Event> {
        self.0.unplaced.get(&id)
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

    pub fn unresolved_deps(self) -> BTreeSet<EventId> {
        let events = self.events();
        let mut missing = BTreeSet::new();
        for (id, event) in events {
            for dep in event.deps() {
                if !events.contains_key(dep) {
                    missing.insert(*dep);
                }
            }
            if let Some(variants) = self.quarantined().get(id) {
                for variant in variants {
                    for dep in variant.deps() {
                        if !events.contains_key(dep) {
                            missing.insert(*dep);
                        }
                    }
                }
            }
        }
        missing
    }
}
