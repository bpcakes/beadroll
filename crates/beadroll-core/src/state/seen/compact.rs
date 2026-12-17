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
    fn distinct_clocks(&self, at: &[usize]) -> bool {
        let words = self.positions.len().div_ceil(64);
        if words > at.len() {
            return false;
        }
        let mut seen = vec![0u64; words];
        for &pos in at {
            let clock = self.clocks.get(pos).copied().unwrap_or(UNOBSERVED);
            if clock == UNOBSERVED {
                continue;
            }
            let Some(word) = seen.get_mut(clock.start / 64) else {
                return false;
            };
            let bit = 1u64 << (clock.start % 64);
            if *word & bit != 0 {
                return false;
            }
            *word |= bit;
        }
        true
    }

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
        // Distinct offsets rule out a repeated clock. A shared offset can
        // still name different sets, so the fallback uses the full key.
        let mut moved = (!self.distinct_clocks(at)).then(HashMap::new);
        for &at in at {
            out.places.push(self.place(at));
            let clock = self.clocks.get(at).copied().unwrap_or(UNOBSERVED);
            if clock == UNOBSERVED {
                out.clocks.push(UNOBSERVED);
                continue;
            }
            let mut copy = || {
                let seen = self.read(clock);
                let set = if let Some(previous) = out.clocks.last()
                    && out
                        .sets
                        .get_index(previous.set.index())
                        .is_some_and(|chains| chains.as_ref() == seen.chains)
                {
                    previous.set
                } else {
                    SetId::from_index(out.sets.insert_full(seen.chains.into()).0)
                };
                let start = out.positions.len();
                out.positions.extend_from_slice(seen.positions);
                Clock { set, start }
            };
            let kept = match &mut moved {
                Some(table) => *table.entry(clock).or_insert_with(copy),
                None => copy(),
            };
            out.clocks.push(kept);
        }
        out
    }
}

#[cfg(test)]
mod clock_tests {
    use super::*;

    fn clock(start: usize, set: usize) -> Clock {
        Clock {
            set: SetId::from_index(set),
            start,
        }
    }

    #[test]
    fn distinct_offsets_are_checked_only_for_selected_observed_rows() {
        let mut ancestry = Ancestry {
            positions: vec![ChainPos::ZERO; 128],
            clocks: vec![
                clock(0, 0),
                clock(63, 0),
                clock(64, 0),
                clock(127, 0),
                clock(64, 1),
                UNOBSERVED,
                clock(128, 0),
                clock(usize::MAX, 0),
            ],
            ..Ancestry::default()
        };
        assert!(ancestry.distinct_clocks(&[0, 1, 2, 3, 5, 5, 99]));
        assert!(!ancestry.distinct_clocks(&[0, 0]));
        assert!(!ancestry.distinct_clocks(&[2, 4]));
        assert!(!ancestry.distinct_clocks(&[1, 6]));
        assert!(!ancestry.distinct_clocks(&[1, 7]));
        ancestry.positions.resize(129, ChainPos::ZERO);
        assert!(!ancestry.distinct_clocks(&[1, 3]));
    }

    #[test]
    fn consecutive_clocks_reuse_the_set_only_when_all_chains_match() {
        let a = ChainId::from_index(1);
        let b = ChainId::from_index(2);
        let c = ChainId::from_index(3);
        let source = Ancestry {
            clocks: vec![
                clock(0, 1),
                clock(2, 1),
                clock(4, 0),
                clock(6, 1),
                clock(8, 1),
            ],
            sets: [Box::<[ChainId]>::from([a, b]), Box::from([a, c])]
                .into_iter()
                .collect(),
            positions: (0..10).map(ChainPos::from_index).collect(),
            ..Ancestry::default()
        };
        let kept = source.kept(&[0, 1, 2, 3, 4]);
        assert_eq!(
            kept.clocks,
            [
                clock(0, 0),
                clock(2, 0),
                clock(4, 1),
                clock(6, 0),
                clock(8, 0)
            ]
        );
        assert!(kept.sets.iter().eq(source.sets.iter().rev()));
        assert_eq!(kept.positions, source.positions);
    }

    #[test]
    fn shared_clocks_reuse_the_first_copy_and_distinct_sets_keep_their_order() {
        let a = ChainId::from_index(1);
        let b = ChainId::from_index(2);
        let c = ChainId::from_index(3);
        let source = Ancestry {
            clocks: vec![
                clock(1, 1),
                UNOBSERVED,
                clock(0, 0),
                clock(1, 1),
                clock(1, 0),
                clock(2, 1),
            ],
            sets: [Box::from([a, b]), Box::from([c])].into_iter().collect(),
            positions: (0..3).map(ChainPos::from_index).collect(),
            ..Ancestry::default()
        };
        for mask in 0..1 << source.clocks.len() {
            let at: Vec<_> = (0..source.clocks.len())
                .filter(|i| mask & (1 << i) != 0)
                .collect();
            let kept = source.kept(&at);
            assert_eq!(kept.places, vec![Place::Nowhere; at.len()]);
            let mut offsets = HashMap::new();
            let mut sets = IndexSet::new();
            let mut positions = Vec::new();
            for (i, &old) in at.iter().enumerate() {
                let key = source.clocks[old];
                if key == UNOBSERVED {
                    assert_eq!(kept.clocks[i], UNOBSERVED);
                    continue;
                }
                let seen = source.read(key);
                let set = sets.insert_full(Box::<[ChainId]>::from(seen.chains)).0;
                let start = *offsets.entry(key).or_insert_with(|| {
                    let start = positions.len();
                    positions.extend_from_slice(seen.positions);
                    start
                });
                assert_eq!(kept.clocks[i], clock(start, set));
            }
            assert!(kept.sets.iter().eq(sets.iter()));
            assert_eq!(kept.positions, positions);
        }
    }
}
