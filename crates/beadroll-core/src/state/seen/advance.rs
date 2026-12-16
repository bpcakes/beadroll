use super::{Ancestry, ChainPos, Clock, EventIndex, Place, SetId};

impl Ancestry {
    pub(crate) fn advance(&mut self, at: usize, causes: &[EventIndex]) -> Option<()> {
        let Place::Sequenced(chain, number) = self.place(at) else {
            return None;
        };
        if causes.is_empty() && number == ChainPos::ZERO {
            let slot = self.clocks.get_mut(at)?;
            let (set, _) = self.sets.insert_full(Box::new([chain]));
            *slot = Clock {
                set: SetId::from_index(set),
                start: self.positions.len(),
            };
            self.positions.push(number);
            return Some(());
        }
        let [cause] = causes else { return None };
        let cause = cause.index();
        if !matches!(self.place(cause), Place::Sequenced(..)) {
            return None;
        }
        let parent = *self.clocks.get(cause)?;
        let seen = self.read(parent);
        let slot = seen.chains.binary_search(&chain).ok()?;
        if seen.positions.get(slot)?.index() != number.index().checked_sub(1)? {
            return None;
        }
        // The parent covers every predecessor. Raising this one entry
        // changes its position but preserves the parent's chain set.
        let width = seen.positions.len();
        let start = self.positions.len();
        *self.clocks.get_mut(at)? = Clock {
            set: parent.set,
            start,
        };
        self.reserve_positions(width);
        if width == 1 {
            self.positions.push(number);
        } else {
            self.positions
                .extend_from_within(parent.start..parent.start + width);
            self.positions[start + slot] = number;
        }
        Some(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::seen::{ChainId, UNOBSERVED, raise};

    fn observed(clock: &[(ChainId, ChainPos)], child: Place) -> Ancestry {
        let placed = Place::Sequenced(ChainId::ZERO, ChainPos::ZERO);
        let mut ancestry = Ancestry {
            places: vec![placed, placed, placed, child],
            clocks: vec![UNOBSERVED; 4],
            ..Ancestry::default()
        };
        let other = [(ChainId::ZERO, ChainPos::from_index(7))];
        ancestry.record(0, &other, &[], "a");
        ancestry.record(1, clock, &[], "a");
        ancestry.record(2, &other, &[], "a");
        ancestry
    }

    fn same(a: &Ancestry, b: &Ancestry) {
        assert_eq!(a.clocks, b.clocks);
        assert_eq!(a.positions, b.positions);
        assert!(a.sets.iter().eq(b.sets.iter()));
        assert_eq!(a.places, b.places);
    }

    #[test]
    fn a_first_event_without_causes_records_just_its_own_chain() {
        for chain in [ChainId::ZERO, ChainId::from_index(7)] {
            let mut fast = observed(&[], Place::Sequenced(chain, ChainPos::ZERO));
            let mut slow = fast.clone();
            let mut clock = vec![(ChainId::from_index(5), ChainPos::from_index(9))];
            slow.gather(&[], &mut clock, &mut Vec::new());
            raise(&mut clock, chain, ChainPos::ZERO);
            slow.record(3, &clock, &[], "a");
            assert_eq!(fast.advance(3, &[]), Some(()));
            same(&fast, &slow);
        }
    }

    #[test]
    fn advancing_one_position_records_the_same_clock_and_keeps_other_rows() {
        let causes = [EventIndex::from_index(1)];
        for width in 1..=12 {
            for i in 0..width {
                for n in [1, 41, u32::MAX as usize] {
                    let chain = ChainId::from_index(i);
                    let number = ChainPos::from_index(n);
                    let entries: Vec<_> = (0..width)
                        .map(|j| {
                            (
                                ChainId::from_index(j),
                                ChainPos::from_index(if i == j { n - 1 } else { j }),
                            )
                        })
                        .collect();
                    let mut fast = observed(&entries, Place::Sequenced(chain, number));
                    let mut slow = fast.clone();
                    let mut clock = Vec::new();
                    slow.gather(&causes, &mut clock, &mut Vec::new());
                    raise(&mut clock, chain, number);
                    slow.record(3, &clock, &causes, "a");
                    assert_eq!(fast.advance(3, &causes), Some(()));
                    same(&fast, &slow);
                }
            }
        }
    }

    #[test]
    fn ineligible_causes_and_gaps_leave_the_clock_arena_untouched() {
        let chain = ChainId::ZERO;
        let pos = ChainPos::from_index;
        let entry = [(chain, pos(2))];
        let cause = EventIndex::from_index(1);
        let next = Place::Sequenced(chain, pos(3));
        let linked = Place::Linked(chain, pos(2));
        let unchanged = |mut ancestry: Ancestry, causes: &[EventIndex]| {
            let before = ancestry.clone();
            assert_eq!(ancestry.advance(3, causes), None);
            same(&ancestry, &before);
        };
        for causes in [&[][..], &[cause, cause], &[EventIndex::from_index(5)]] {
            unchanged(observed(&entry, next), causes);
        }
        for child in [
            Place::Nowhere,
            linked,
            Place::Sequenced(ChainId::from_index(1), pos(3)),
            Place::Sequenced(chain, pos(0)),
            Place::Sequenced(chain, pos(2)),
            Place::Sequenced(chain, pos(4)),
        ] {
            unchanged(observed(&entry, child), &[cause]);
        }
        let mut parent = observed(&entry, next);
        parent.places[1] = linked;
        unchanged(parent, &[cause]);
        let mut parent = observed(&entry, next);
        parent.clocks[1] = UNOBSERVED;
        unchanged(parent, &[cause]);
    }
}
