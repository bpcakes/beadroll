use std::collections::HashMap;
use std::fmt;

use indexmap::{IndexMap, IndexSet};

use crate::id::EventId;
use crate::journal::Event;
use crate::order::{position, resolve_at};
use crate::state::actor_of;

macro_rules! index_methods {
    () => {
        pub(crate) fn from_index(n: usize) -> Self {
            Self(position(n))
        }

        pub(crate) const fn index(self) -> usize {
            self.0 as usize
        }
    };
    (stored, $read:vis) => {
        index_methods!();

        $read const fn from_raw(n: u32) -> Self {
            Self(n)
        }

        const fn as_u32(self) -> u32 {
            self.0
        }
    };
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct ChainId(u32);

impl ChainId {
    pub(super) const ZERO: Self = Self(0);

    index_methods!(stored, pub(super));

    fn offset_from(self, base: ChainId) -> Option<usize> {
        self.0.checked_sub(base.0).map(|n| n as usize)
    }

    fn plus(self, offset: usize) -> Self {
        Self(self.0.saturating_add(position(offset)))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct ChainPos(u32);

impl ChainPos {
    pub(super) const ZERO: Self = Self(0);

    index_methods!(stored, pub(crate));
}

impl fmt::Display for ChainPos {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct SetId(u32);

impl SetId {
    const UNOBSERVED: Self = Self(u32::MAX);

    index_methods!(stored, pub(self));
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct EventIndex(u32);

impl EventIndex {
    pub(crate) const ZERO: Self = Self(0);

    index_methods!();
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Place {
    Nowhere,
    Sequenced(ChainId, ChainPos),
    Linked(ChainId, ChainPos),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct Clock {
    set: SetId,
    start: usize,
}

const UNOBSERVED: Clock = Clock {
    set: SetId::UNOBSERVED,
    start: usize::MAX,
};

const GROWTH: usize = 1 << 12;

#[derive(Clone, Copy)]
struct Seen<'a> {
    chains: &'a [ChainId],
    positions: &'a [ChainPos],
}

impl Seen<'_> {
    fn reached(self, chain: ChainId) -> Option<ChainPos> {
        let at = self.chains.binary_search(&chain).ok()?;
        self.positions.get(at).copied()
    }

    fn entries(self) -> impl Iterator<Item = (ChainId, ChainPos)> {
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
    sets: IndexSet<Box<[ChainId]>>,
    positions: Vec<ChainPos>,
    sequenced: ChainId,
    lengths: Vec<u32>,
    last: HashMap<String, ChainId>,
}

impl Ancestry {
    pub(crate) fn place(&self, at: usize) -> Place {
        self.places.get(at).copied().unwrap_or(Place::Nowhere)
    }

    fn clock(&self, at: usize) -> Seen<'_> {
        self.read(self.clocks.get(at).copied().unwrap_or(UNOBSERVED))
    }

    #[cfg(test)]
    pub(crate) fn clock_entries(&self, at: usize) -> Vec<(ChainId, ChainPos)> {
        self.clock(at).entries().collect()
    }

    fn read(&self, clock: Clock) -> Seen<'_> {
        let chains = (self.sets.get_index(clock.set.index())).map_or(&[][..], |set| &set[..]);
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

    fn reached(&self, at: usize, chain: ChainId) -> Option<ChainPos> {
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
        causes: &[EventIndex],
        out: &mut Vec<(ChainId, ChainPos)>,
        spare: &mut Vec<(ChainId, ChainPos)>,
    ) {
        out.clear();
        let mut observed = (causes.iter())
            .map(|cause| cause.index())
            .filter(|cause| self.observed(*cause));
        let Some(first) = observed.next() else {
            return;
        };
        out.extend(self.clock(first).entries());
        if let Place::Linked(chain, position) = self.place(first) {
            raise(out, chain, position);
        }
        for cause in observed {
            merge_clock(out, self.clock(cause).entries(), spare);
            if let Place::Linked(chain, position) = self.place(cause) {
                raise(out, chain, position);
            }
        }
    }

    pub(crate) fn record(
        &mut self,
        at: usize,
        clock: &[(ChainId, ChainPos)],
        causes: &[EventIndex],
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
                self.sequenced.plus(self.lengths.len().saturating_sub(1))
            }
        };
        let Some(length) = chain
            .offset_from(self.sequenced)
            .and_then(|n| self.lengths.get_mut(n))
        else {
            return;
        };
        if let Some(place) = self.places.get_mut(at) {
            *place = Place::Linked(chain, ChainPos::from_raw(*length));
        }
        *length = length.saturating_add(1);
        match self.last.get_mut(replica) {
            Some(last) => *last = chain,
            None => {
                self.last.insert(replica.to_owned(), chain);
            }
        }
    }

    fn recorded(&self, causes: &[EventIndex]) -> impl Iterator<Item = Clock> {
        (causes.iter())
            .filter_map(|cause| self.clocks.get(cause.index()).copied())
            .filter(|clock| *clock != UNOBSERVED)
    }

    fn set_of(&mut self, clock: &[(ChainId, ChainPos)], causes: &[EventIndex]) -> SetId {
        let chains = clock.iter().map(|(chain, _)| *chain);
        let known = self.recorded(causes).map(|cause| cause.set).find(|set| {
            (self.sets.get_index(set.index()))
                .is_some_and(|set| set.iter().copied().eq(chains.clone()))
        });
        known.unwrap_or_else(|| SetId::from_index(self.sets.insert_full(chains.collect()).0))
    }

    fn append(&mut self, clock: &[(ChainId, ChainPos)]) -> usize {
        let start = self.positions.len();
        if self.positions.capacity() - start < clock.len() {
            let more = clock.len().max(start / 8).max(GROWTH);
            self.positions.reserve_exact(more);
        }
        self.positions
            .extend(clock.iter().map(|(_, position)| *position));
        start
    }

    fn extends(&self, clock: &[(ChainId, ChainPos)], chain: ChainId) -> bool {
        let length = chain
            .offset_from(self.sequenced)
            .and_then(|n| self.lengths.get(n))
            .copied()
            .unwrap_or(0);
        length > 0 && reached(clock, chain) == Some(ChainPos::from_raw(length - 1))
    }
}

pub(crate) fn reached<C: Copy + Ord, P: Copy>(clock: &[(C, P)], chain: C) -> Option<P> {
    clock
        .binary_search_by_key(&chain, |(c, _)| *c)
        .ok()
        .and_then(|at| clock.get(at))
        .map(|(_, position)| *position)
}

pub(crate) fn merge_clock<C: Copy + Ord, P: Copy + Ord>(
    clock: &mut Vec<(C, P)>,
    other: impl Iterator<Item = (C, P)>,
    spare: &mut Vec<(C, P)>,
) {
    spare.clear();
    let (mut mine, mut theirs) = (clock.iter().copied().peekable(), other.peekable());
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

pub(crate) fn raise<C: Copy + Ord, P: Copy + Ord>(clock: &mut Vec<(C, P)>, chain: C, position: P) {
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
    pub(crate) applicable: Vec<Vec<ChainPos>>,
    pub(crate) ancestry: Ancestry,
    pub(crate) chain_breaks: IndexMap<String, Vec<usize>>,
}

// Sequential and round-robin reads have a stable stride. Stop guessing on irregular chains.
#[derive(Default)]
struct ChainCursor {
    previous: usize,
    next: usize,
    misses: u8,
}

impl ChainCursor {
    fn find(&mut self, events: &IndexMap<EventId, Event>, id: &EventId) -> Option<usize> {
        if self.misses >= 4 {
            return events.get_index_of(id);
        }
        let found = resolve_at(events, id, self.next);
        if found == Some(self.next) {
            self.misses = 0;
        } else {
            self.misses += 1;
        }
        let at = found?;
        self.next = at.saturating_add(at.saturating_sub(self.previous).max(1));
        self.previous = at;
        Some(at)
    }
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
        let mut start = 0usize;
        for (replica, ids) in order.values().enumerate() {
            let mut positions = Vec::new();
            let mut cursor = ChainCursor {
                previous: start,
                next: start,
                misses: 0,
            };
            start = start.saturating_add(ids.len());
            for (number, id) in ids.iter().enumerate() {
                let Some(at) = cursor.find(&events, id) else {
                    continue;
                };
                let position = ChainPos::from_index(number);
                if let Some(place) = places.get_mut(at) {
                    *place = Place::Sequenced(ChainId::from_index(replica), position);
                }
                if !placeholder(at) {
                    positions.push(position);
                }
            }
            applicable.push(positions);
        }
        let ancestry = Ancestry {
            places,
            clocks: vec![UNOBSERVED; events.len()],
            sets: IndexSet::new(),
            positions: Vec::new(),
            sequenced: ChainId::from_index(replicas.len()),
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
}

mod chain;
mod codec;
mod compact;

pub(crate) use codec::Arena;

#[cfg(test)]
mod tests;
