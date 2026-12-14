use std::collections::{HashMap, HashSet};

use indexmap::{IndexMap, IndexSet};

use crate::id::EventId;
use crate::journal::Event;

use super::{Ancestry, ChainId, ChainPos, Clock, Knowledge, Place, SetId, UNOBSERVED};

impl Knowledge {
    pub(crate) fn kept(&self, keep: &HashSet<EventId>) -> Knowledge {
        let at: Vec<usize> = (self.events.keys().enumerate())
            .filter(|(_, id)| keep.contains(id))
            .map(|(at, _)| at)
            .collect();
        let events: IndexMap<EventId, Event> = (at.iter())
            .filter_map(|at| self.events.get_index(*at))
            .map(|(id, event)| (*id, event.clone()))
            .collect();
        let applicable = (self.applicable.iter())
            .map(|positions| positions.last().copied().into_iter().collect())
            .collect();
        Knowledge {
            events,
            replicas: self.replicas.clone(),
            applicable,
            ancestry: self.ancestry.kept(&at),
            chain_breaks: self.chain_breaks.clone(),
        }
    }

    pub(crate) fn push(&mut self, event: Event, number: Option<ChainPos>) -> Option<usize> {
        let place = match number {
            Some(number) => {
                let chain = (self.replicas.iter()).position(|name| name == event.replica())?;
                let positions = self.applicable.get_mut(chain)?;
                positions.push(number);
                Place::Sequenced(ChainId::from_index(chain), number)
            }
            None => Place::Nowhere,
        };
        let at = self.events.len();
        self.events.insert(event.id(), event);
        self.ancestry.places.push(place);
        self.ancestry.clocks.push(UNOBSERVED);
        Some(at)
    }
}

impl Ancestry {
    fn kept(&self, at: &[usize]) -> Ancestry {
        let mut out = Ancestry {
            places: Vec::with_capacity(at.len()),
            clocks: Vec::with_capacity(at.len()),
            sets: IndexSet::new(),
            positions: Vec::new(),
            sequenced: self.sequenced,
            lengths: self.lengths.clone(),
            last: self.last.clone(),
        };
        let mut moved: HashMap<Clock, Clock> = HashMap::new();
        for &at in at {
            out.places.push(self.place(at));
            let clock = self.clocks.get(at).copied().unwrap_or(UNOBSERVED);
            if clock == UNOBSERVED {
                out.clocks.push(UNOBSERVED);
                continue;
            }
            let kept = *moved.entry(clock).or_insert_with(|| {
                let seen = self.read(clock);
                let set = out.sets.insert_full(seen.chains.into()).0;
                let start = out.positions.len();
                out.positions.extend_from_slice(seen.positions);
                Clock {
                    set: SetId::from_index(set),
                    start,
                }
            });
            out.clocks.push(kept);
        }
        out
    }
}
