use std::collections::HashMap;

use indexmap::{IndexMap, IndexSet};

use crate::id::EventId;
use crate::journal::Event;
use crate::order::position;
use crate::state::actor_of;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Place {
    Nowhere,
    Sequenced(u32, u32),
    Linked(u32, u32),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct Clock {
    set: u32,
    start: usize,
}

const UNOBSERVED: Clock = Clock {
    set: u32::MAX,
    start: usize::MAX,
};

const GROWTH: usize = 1 << 12;

#[derive(Clone, Copy)]
struct Seen<'a> {
    chains: &'a [u32],
    positions: &'a [u32],
}

impl Seen<'_> {
    fn reached(self, chain: u32) -> Option<u32> {
        let at = self.chains.binary_search(&chain).ok()?;
        self.positions.get(at).copied()
    }

    fn entries(self) -> impl Iterator<Item = (u32, u32)> {
        self.chains
            .iter()
            .copied()
            .zip(self.positions.iter().copied())
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Ancestry {
    places: Vec<Place>,
    clocks: Vec<Clock>,
    sets: IndexSet<Box<[u32]>>,
    positions: Vec<u32>,
    sequenced: u32,
    lengths: Vec<u32>,
    last: HashMap<String, u32>,
}

impl Ancestry {
    pub(crate) fn place(&self, at: usize) -> Place {
        self.places.get(at).copied().unwrap_or(Place::Nowhere)
    }

    fn clock(&self, at: usize) -> Seen<'_> {
        self.read(self.clocks.get(at).copied().unwrap_or(UNOBSERVED))
    }

    fn read(&self, clock: Clock) -> Seen<'_> {
        let chains = (self.sets.get_index(clock.set as usize)).map_or(&[][..], |set| &set[..]);
        let end = clock.start.saturating_add(chains.len());
        match self.positions.get(clock.start..end) {
            Some(positions) => Seen { chains, positions },
            None => Seen {
                chains: &[],
                positions: &[],
            },
        }
    }

    pub(crate) fn observed(&self, at: usize) -> bool {
        self.clocks
            .get(at)
            .is_some_and(|clock| *clock != UNOBSERVED)
    }

    fn reached(&self, at: usize, chain: u32) -> Option<u32> {
        self.clock(at).reached(chain)
    }

    pub(crate) fn reaches(&self, at: usize, other: usize) -> bool {
        match self.place(other) {
            Place::Sequenced(chain, position) | Place::Linked(chain, position) => {
                self.reached(at, chain).is_some_and(|seen| seen >= position)
            }
            Place::Nowhere => false,
        }
    }

    pub(crate) fn gather(
        &self,
        causes: &[u32],
        out: &mut Vec<(u32, u32)>,
        spare: &mut Vec<(u32, u32)>,
    ) {
        out.clear();
        let mut observed = (causes.iter())
            .map(|cause| *cause as usize)
            .filter(|cause| self.observed(*cause));
        let Some(first) = observed.next() else {
            return;
        };
        out.extend(self.clock(first).entries());
        if let Place::Linked(chain, position) = self.place(first) {
            raise(out, chain, position);
        }
        for cause in observed {
            merge(out, self.clock(cause), spare);
            if let Place::Linked(chain, position) = self.place(cause) {
                raise(out, chain, position);
            }
        }
    }

    pub(crate) fn record(
        &mut self,
        at: usize,
        clock: &[(u32, u32)],
        causes: &[u32],
        replica: &str,
    ) {
        let same = self
            .recorded(causes)
            .find(|recorded| self.read(*recorded).entries().eq(clock.iter().copied()));
        let recorded = match same {
            Some(recorded) => recorded,
            None => Clock {
                set: self.set_of(clock, causes),
                start: self.append(clock),
            },
        };
        if let Some(slot) = self.clocks.get_mut(at) {
            *slot = recorded;
        }
        if self.place(at) != Place::Nowhere {
            return;
        }
        let found = self
            .last
            .get(replica)
            .copied()
            .filter(|chain| self.extends(clock, *chain))
            .or_else(|| {
                clock
                    .iter()
                    .map(|(chain, _)| *chain)
                    .find(|chain| *chain >= self.sequenced && self.extends(clock, *chain))
            });
        let chain = match found {
            Some(chain) => chain,
            None => {
                self.lengths.push(0);
                self.sequenced
                    .saturating_add(position(self.lengths.len().saturating_sub(1)))
            }
        };
        let Some(length) = chain
            .checked_sub(self.sequenced)
            .and_then(|n| self.lengths.get_mut(n as usize))
        else {
            return;
        };
        if let Some(place) = self.places.get_mut(at) {
            *place = Place::Linked(chain, *length);
        }
        *length = length.saturating_add(1);
        match self.last.get_mut(replica) {
            Some(last) => *last = chain,
            None => {
                self.last.insert(replica.to_owned(), chain);
            }
        }
    }

    fn recorded(&self, causes: &[u32]) -> impl Iterator<Item = Clock> {
        (causes.iter())
            .filter_map(|cause| self.clocks.get(*cause as usize).copied())
            .filter(|clock| *clock != UNOBSERVED)
    }

    fn set_of(&mut self, clock: &[(u32, u32)], causes: &[u32]) -> u32 {
        let chains = clock.iter().map(|(chain, _)| *chain);
        let known = self.recorded(causes).map(|cause| cause.set).find(|set| {
            (self.sets.get_index(*set as usize))
                .is_some_and(|set| set.iter().copied().eq(chains.clone()))
        });
        known.unwrap_or_else(|| position(self.sets.insert_full(chains.collect()).0))
    }

    fn append(&mut self, clock: &[(u32, u32)]) -> usize {
        let start = self.positions.len();
        if self.positions.capacity() - start < clock.len() {
            let more = clock.len().max(start / 8).max(GROWTH);
            self.positions.reserve_exact(more);
        }
        self.positions
            .extend(clock.iter().map(|(_, position)| *position));
        start
    }

    fn extends(&self, clock: &[(u32, u32)], chain: u32) -> bool {
        let length = chain
            .checked_sub(self.sequenced)
            .and_then(|n| self.lengths.get(n as usize))
            .copied()
            .unwrap_or(0);
        length > 0 && reached(clock, chain) == Some(length - 1)
    }
}

pub(crate) fn reached(clock: &[(u32, u32)], chain: u32) -> Option<u32> {
    clock
        .binary_search_by_key(&chain, |(c, _)| *c)
        .ok()
        .and_then(|at| clock.get(at))
        .map(|(_, position)| *position)
}

fn merge(clock: &mut Vec<(u32, u32)>, other: Seen<'_>, spare: &mut Vec<(u32, u32)>) {
    spare.clear();
    let (mut mine, mut theirs) = (clock.iter().copied().peekable(), other.entries().peekable());
    loop {
        let next = match (mine.peek(), theirs.peek()) {
            (Some(a), Some(b)) if a.0 == b.0 => {
                let entry = (a.0, a.1.max(b.1));
                mine.next();
                theirs.next();
                entry
            }
            (Some(a), Some(b)) if a.0 < b.0 => {
                let entry = *a;
                mine.next();
                entry
            }
            (_, Some(b)) => {
                let entry = *b;
                theirs.next();
                entry
            }
            (Some(a), None) => {
                let entry = *a;
                mine.next();
                entry
            }
            (None, None) => break,
        };
        spare.push(next);
    }
    std::mem::swap(clock, spare);
}

pub(crate) fn raise(clock: &mut Vec<(u32, u32)>, chain: u32, position: u32) {
    match clock.binary_search_by_key(&chain, |(c, _)| *c) {
        Ok(at) => {
            if let Some(entry) = clock.get_mut(at) {
                entry.1 = entry.1.max(position);
            }
        }
        Err(at) => clock.insert(at, (chain, position)),
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Knowledge {
    pub(crate) events: IndexMap<EventId, Event>,
    pub(crate) replicas: Vec<String>,
    pub(crate) applicable: Vec<Vec<u32>>,
    pub(crate) ancestry: Ancestry,
    pub(crate) chain_breaks: IndexMap<String, Vec<usize>>,
}

impl Knowledge {
    pub(crate) fn new(
        events: IndexMap<EventId, Event>,
        order: &IndexMap<String, Vec<EventId>>,
        placeholder: impl Fn(usize) -> bool,
    ) -> Knowledge {
        let replicas: Vec<String> = order.keys().cloned().collect();
        let mut places = vec![Place::Nowhere; events.len()];
        let mut applicable = Vec::with_capacity(replicas.len());
        for (replica, ids) in order.values().enumerate() {
            let mut positions = Vec::new();
            for (number, id) in ids.iter().enumerate() {
                let Some(at) = events.get_index_of(id) else {
                    continue;
                };
                if let Some(place) = places.get_mut(at) {
                    *place = Place::Sequenced(position(replica), position(number));
                }
                if !placeholder(at) {
                    positions.push(position(number));
                }
            }
            applicable.push(positions);
        }
        let ancestry = Ancestry {
            places,
            clocks: vec![UNOBSERVED; events.len()],
            sets: IndexSet::new(),
            positions: Vec::new(),
            sequenced: position(replicas.len()),
            lengths: Vec::new(),
            last: HashMap::new(),
        };
        Knowledge {
            events,
            replicas,
            applicable,
            ancestry,
            chain_breaks: IndexMap::new(),
        }
    }

    pub(crate) fn saw(&self, event: EventId, other: EventId) -> bool {
        self.events
            .get_index_of(&event)
            .is_some_and(|at| self.saw_at(at, other))
    }

    pub(crate) fn saw_at(&self, at: usize, other: EventId) -> bool {
        if self
            .events
            .get_index(at)
            .is_some_and(|(_, event)| event.deps().contains(&other))
        {
            return true;
        }
        self.events
            .get_index_of(&other)
            .is_some_and(|other| self.ancestry.reaches(at, other))
    }

    pub(crate) fn who(&self, event: EventId) -> Option<String> {
        let event = self.events.get(&event)?;
        Some(actor_of(event))
    }

    #[cfg(test)]
    pub(crate) fn record_of(&self, at: usize) -> Option<String> {
        let (id, event) = self.events.get_index(at)?;
        let seen: Vec<(u32, u32)> = self.ancestry.clock(at).entries().collect();
        Some(format!(
            "{id} {:?} {} {:?} {:?} {seen:?}",
            event.deps(),
            event.replica(),
            event.actor(),
            self.ancestry.place(at),
        ))
    }
}

mod chain;
mod codec;
mod compact;

pub(crate) use codec::Arena;

#[cfg(test)]
mod tests;
