use std::collections::HashMap;

use crate::id::EventId;

use super::{ChainId, Knowledge, Place};

impl Knowledge {
    pub(crate) fn misses_predecessor(&self, machine: &str, causes: &[EventId]) -> bool {
        let Some(chain) = (self.replicas.iter()).position(|name| name == machine) else {
            return false;
        };
        let Some(&predecessor) = self.applicable.get(chain).and_then(|at| at.last()) else {
            return false;
        };
        let chain = ChainId::from_index(chain);
        let ancestry = &self.ancestry;
        !(causes.iter())
            .filter_map(|cause| self.events.get_index_of(cause))
            .filter(|at| ancestry.observed(*at))
            .any(|at| {
                ancestry
                    .reached(at, chain)
                    .is_some_and(|seen| seen >= predecessor)
            })
    }

    pub(crate) fn places_last(&self, tails: &HashMap<String, EventId>) -> bool {
        let mut named = 0;
        for (chain, machine) in self.replicas.iter().enumerate() {
            let Some(&last) = self.applicable.get(chain).and_then(|at| at.last()) else {
                continue;
            };
            let at = (tails.get(machine)).and_then(|tail| self.events.get_index_of(tail));
            if at.map(|at| self.ancestry.place(at))
                != Some(Place::Sequenced(ChainId::from_index(chain), last))
            {
                return false;
            }
            named += 1;
        }
        named == tails.len()
    }

    pub(crate) fn last_broke_chain(&self, machine: &str) -> bool {
        let Some(chain) = (self.replicas.iter()).position(|name| name == machine) else {
            return false;
        };
        let Some(&last) = self.applicable.get(chain).and_then(|at| at.last()) else {
            return false;
        };
        (self.chain_breaks.get(machine)).is_some_and(|breaks| breaks.contains(&last.index()))
    }

    pub(crate) fn observed(&self, id: EventId) -> bool {
        (self.events.get_index_of(&id)).is_some_and(|at| self.ancestry.observed(at))
    }

    pub(crate) fn waits(&self, id: EventId) -> bool {
        (self.events.get_index_of(&id)).is_some_and(|at| !self.ancestry.observed(at))
    }

    pub(crate) fn predecessors(&self) -> HashMap<String, EventId> {
        let mut found = HashMap::new();
        for (at, id) in self.events.keys().enumerate() {
            let Place::Sequenced(chain, number) = self.ancestry.place(at) else {
                continue;
            };
            let last = (self.applicable.get(chain.index())).and_then(|at| at.last());
            if last == Some(&number)
                && let Some(machine) = self.replicas.get(chain.index())
            {
                found.insert(machine.clone(), *id);
            }
        }
        found
    }
}
