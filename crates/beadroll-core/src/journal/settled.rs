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
        self.heads(0..self.events().len(), self.events().values())
    }

    pub(crate) fn placed_frontier(self, ordered: &[usize]) -> Vec<EventId> {
        let trusted = ordered.iter().filter_map(|&at| {
            let (id, event) = self.events().get_index(at)?;
            (!self.quarantined().contains_key(id)).then_some(event)
        });
        self.heads(ordered.iter().copied(), trusted)
    }

    fn heads(
        self,
        candidates: impl Iterator<Item = usize>,
        dependents: impl Iterator<Item = &'a Event>,
    ) -> Vec<EventId> {
        let events = self.events();
        let parents = dependents
            .flat_map(Event::deps)
            .filter_map(|dep| events.get_index_of(dep));
        self.heads_at(candidates, parents)
    }

    pub(crate) fn heads_at(
        self,
        candidates: impl Iterator<Item = usize>,
        parents: impl Iterator<Item = usize>,
    ) -> Vec<EventId> {
        let events = self.events();
        let mut referenced = vec![false; events.len()];
        for at in parents {
            if let Some(flag) = referenced.get_mut(at) {
                *flag = true;
            }
        }
        let mut heads: Vec<_> = candidates
            .filter(|&at| referenced.get(at) == Some(&false))
            .filter_map(|at| events.get_index(at).map(|(id, _)| *id))
            .collect();
        heads.sort_unstable();
        heads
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
