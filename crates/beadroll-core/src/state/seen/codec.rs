use std::collections::HashMap;
use std::ops::Range;

use indexmap::IndexSet;

use super::{ChainId, ChainPos, Clock, Knowledge, Place, SetId, UNOBSERVED};
use crate::journal::Event;
use crate::projection::codec::{Reader, TrailerReader, TrailerWriter, Unreadable, Writer};

impl Knowledge {
    pub(crate) fn write_records(&self, w: &mut Writer, from: usize) {
        for (id, event) in self.events.iter().skip(from) {
            w.id(*id);
            w.ids(event.deps().iter());
            w.name(event.shared_replica());
            w.optional_shared(event.shared_actor());
        }
    }

    pub(crate) fn read_records(&mut self, r: &mut Reader<'_>, n: usize) -> Result<(), Unreadable> {
        self.events.reserve_exact(n);
        for _ in 0..n {
            let id = r.id()?;
            let deps = r.ids()?.into_boxed_slice();
            let event = Event::applied(id, deps, r.name()?, r.optional_shared()?);
            if self.events.insert(id, event).is_some() {
                return Err(Unreadable("an event twice"));
            }
        }
        Ok(())
    }

    pub(crate) fn write_places(&self, w: &mut Writer, from: usize) {
        for place in self.ancestry.places.iter().skip(from) {
            let (kind, chain, position) = match place {
                Place::Nowhere => (0, ChainId::ZERO, ChainPos::ZERO),
                Place::Sequenced(chain, position) => (1, *chain, *position),
                Place::Linked(chain, position) => (2, *chain, *position),
            };
            w.byte(kind);
            w.number(u64::from(chain.as_u32()));
            w.number(u64::from(position.as_u32()));
        }
    }

    pub(crate) fn read_places(&mut self, r: &mut Reader<'_>, n: usize) -> Result<(), Unreadable> {
        let places = &mut self.ancestry.places;
        places.reserve(n);
        for _ in 0..n {
            let (kind, chain, position) = (r.byte()?, r.small()?, r.small()?);
            let (chain, position) = (ChainId::from_raw(chain), ChainPos::from_raw(position));
            places.push(match kind {
                0 => Place::Nowhere,
                1 => Place::Sequenced(chain, position),
                2 => Place::Linked(chain, position),
                _ => return Err(Unreadable("a place")),
            });
        }
        Ok(())
    }

    pub(crate) fn write_clocks(&self, w: &mut Writer, from: usize) {
        for clock in self.ancestry.clocks.iter().skip(from) {
            w.byte(u8::from(*clock != UNOBSERVED));
            if *clock != UNOBSERVED {
                w.number(u64::from(clock.set.as_u32()));
                w.count(clock.start);
            }
        }
    }

    pub(crate) fn read_clocks(&mut self, r: &mut Reader<'_>, n: usize) -> Result<(), Unreadable> {
        let clocks = &mut self.ancestry.clocks;
        clocks.reserve(n);
        for _ in 0..n {
            clocks.push(if r.flag()? {
                Clock {
                    set: SetId::from_raw(r.small()?),
                    start: r.index()?,
                }
            } else {
                UNOBSERVED
            });
        }
        Ok(())
    }

    pub(crate) fn write_chains(&self, w: &mut Writer) {
        w.count(self.replicas.len());
        for replica in &self.replicas {
            w.text(replica);
        }
        w.count(self.applicable.len());
        for positions in &self.applicable {
            w.count(positions.len());
            for position in positions {
                w.number(u64::from(position.as_u32()));
            }
        }
        let ancestry = &self.ancestry;
        w.number(u64::from(ancestry.sequenced.as_u32()));
        w.count(ancestry.lengths.len());
        for length in &ancestry.lengths {
            w.number(u64::from(*length));
        }
        let mut last: Vec<(&String, &ChainId)> = ancestry.last.iter().collect();
        last.sort();
        w.count(last.len());
        for (replica, chain) in last {
            w.text(replica);
            w.number(u64::from(chain.as_u32()));
        }
    }

    pub(crate) fn read_chains(&mut self, r: &mut Reader<'_>) -> Result<(), Unreadable> {
        self.replicas = (0..r.count()?)
            .map(|_| r.text())
            .collect::<Result<_, _>>()?;
        let mut applicable = Vec::new();
        for _ in 0..r.count()? {
            let positions = (0..r.count()?)
                .map(|_| r.small().map(ChainPos::from_raw))
                .collect::<Result<_, _>>()?;
            applicable.push(positions);
        }
        self.applicable = applicable;
        let ancestry = &mut self.ancestry;
        ancestry.sequenced = ChainId::from_raw(r.small()?);
        ancestry.lengths = (0..r.count()?)
            .map(|_| r.small())
            .collect::<Result<_, _>>()?;
        let mut last = HashMap::new();
        for _ in 0..r.count()? {
            let replica = r.text()?;
            last.insert(replica, ChainId::from_raw(r.small()?));
        }
        ancestry.last = last;
        Ok(())
    }

    pub(crate) fn arena(&self) -> (usize, usize) {
        (self.ancestry.sets.len(), self.ancestry.positions.len())
    }

    pub(crate) fn write_arena(&self, w: &mut TrailerWriter, stored: Option<Arena<'_>>) {
        let ancestry = &self.ancestry;
        let (sets, positions) = stored.map_or((0, 0), |arena| arena.counts);
        w.count(ancestry.sets.len());
        if let Some(arena) = stored {
            w.copy(arena.sets);
        }
        for set in ancestry.sets.iter().skip(sets) {
            w.count(set.len());
            for chain in set.iter() {
                w.number(u64::from(chain.as_u32()));
            }
        }
        w.count(ancestry.positions.len());
        if let Some(arena) = stored {
            w.copy(arena.positions);
        }
        for position in ancestry.positions.iter().skip(positions) {
            w.number(u64::from(position.as_u32()));
        }
    }

    pub(crate) fn read_arena(
        &mut self,
        r: &mut TrailerReader<'_>,
    ) -> Result<(Range<usize>, Range<usize>), Unreadable> {
        let n = r.count()?;
        let from = r.at();
        let mut sets = IndexSet::with_capacity(n);
        for _ in 0..n {
            let set: Box<[ChainId]> = (0..r.count()?)
                .map(|_| r.small().map(ChainId::from_raw))
                .collect::<Result<_, _>>()?;
            if !sets.insert(set) {
                return Err(Unreadable("a chain set twice"));
            }
        }
        let set_bytes = from..r.at();
        let n = r.count()?;
        let from = r.at();
        let positions = (0..n)
            .map(|_| r.small().map(ChainPos::from_raw))
            .collect::<Result<_, _>>()?;
        let position_bytes = from..r.at();
        let ancestry = &mut self.ancestry;
        ancestry.sets = sets;
        ancestry.positions = positions;
        let events = self.events.len();
        if ancestry.places.len() != events || ancestry.clocks.len() != events {
            return Err(Unreadable("places"));
        }
        Ok((set_bytes, position_bytes))
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Arena<'a> {
    pub(crate) counts: (usize, usize),
    pub(crate) sets: &'a [u8],
    pub(crate) positions: &'a [u8],
}
