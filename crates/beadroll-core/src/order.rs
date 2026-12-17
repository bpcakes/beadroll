use std::cmp::Reverse;
use std::collections::{BTreeSet, BinaryHeap};

use indexmap::IndexMap;

use crate::id::EventId;
use crate::journal::{Event, SettledJournal};
use crate::state::EventIndex;

pub fn effective_deps(journal: SettledJournal<'_>, id: EventId) -> Option<Vec<EventId>> {
    journal.event(id).map(|event| settled_deps(journal, event))
}

fn settled_deps(journal: SettledJournal<'_>, event: &Event) -> Vec<EventId> {
    let Some(variants) = journal.quarantined().get(&event.id()) else {
        return event.deps().to_vec();
    };
    if !event.deps().is_empty() {
        return event
            .deps()
            .iter()
            .copied()
            .filter(|dep| journal.event(*dep).is_some())
            .collect();
    }
    let mut common: Option<BTreeSet<EventId>> = None;
    for variant in variants {
        let deps: BTreeSet<EventId> = (variant.deps().iter().copied())
            .filter(|dep| journal.event(*dep).is_some())
            .collect();
        common = Some(match common {
            None => deps,
            Some(common) => common.intersection(&deps).copied().collect(),
        });
    }
    common.unwrap_or_default().into_iter().collect()
}

pub fn causal_order(journal: SettledJournal<'_>) -> (Vec<EventId>, Vec<EventId>) {
    let (order, _) = Order::of(journal);
    let ids = |at: &[usize]| -> Vec<EventId> {
        at.iter()
            .filter_map(|at| journal.events().get_index(*at))
            .map(|(id, _)| *id)
            .collect()
    };
    (ids(&order.ordered), ids(&order.pending))
}

pub(crate) struct Order {
    pub(crate) ordered: Vec<usize>,
    pub(crate) pending: Vec<usize>,
    pub(crate) loose: bool,
    causes: Lists,
}

#[derive(Default)]
struct Lists {
    starts: Vec<usize>,
    items: Vec<EventIndex>,
}

pub(crate) fn position(n: usize) -> u32 {
    u32::try_from(n).unwrap_or(u32::MAX)
}

const RECENT_WRITERS: usize = 8;
const MISS_LIMIT: usize = 8;

#[derive(Default)]
struct Recent {
    writers: [usize; RECENT_WRITERS],
    positions: [usize; RECENT_WRITERS],
    next: usize,
    misses: usize,
}

impl Recent {
    fn new(writers: usize) -> Self {
        Self {
            misses: if writers > RECENT_WRITERS {
                MISS_LIMIT
            } else {
                0
            },
            ..Self::default()
        }
    }

    fn remember(&mut self, replica: &str, at: usize) -> usize {
        // Interned strings make the address a cheap hint. The event ID still decides.
        let key = replica.as_ptr().addr();
        if let Some(slot) = self.writers.iter().position(|&writer| writer == key)
            && let Some(prior) = self.positions.get_mut(slot)
        {
            return std::mem::replace(prior, at);
        }
        let slot = self.next % self.writers.len();
        if let (Some(writer), Some(prior)) =
            (self.writers.get_mut(slot), self.positions.get_mut(slot))
        {
            *writer = key;
            *prior = at;
        }
        self.next = (slot + 1) % self.writers.len();
        at.saturating_sub(1)
    }

    fn extend(
        &mut self,
        events: &IndexMap<EventId, Event>,
        deps: &[EventId],
        prior: Option<usize>,
        out: &mut Vec<EventIndex>,
    ) {
        if let (Some(at), [dep]) = (prior, deps) {
            let found = resolve_at(events, dep, at);
            if found == Some(at) {
                self.misses = self.misses.saturating_sub(1);
            } else {
                self.misses += 1;
            }
            if let Some(at) = found {
                out.push(EventIndex::from_index(at));
            }
        } else {
            let held = deps.iter().filter_map(|dep| events.get_index_of(dep));
            out.extend(held.map(EventIndex::from_index));
        }
    }

    fn prior(&mut self, event: &Event, at: usize) -> Option<usize> {
        (self.misses < MISS_LIMIT).then(|| self.remember(event.replica(), at))
    }
}

// The map stays fixed during ordering and clock construction. Only a full key match counts.
pub(crate) fn resolve_at(
    events: &IndexMap<EventId, Event>,
    id: &EventId,
    at: usize,
) -> Option<usize> {
    match events.get_index(at) {
        Some((key, _)) if key == id => Some(at),
        _ => events.get_index_of(id),
    }
}

impl Lists {
    fn get(&self, at: usize) -> &[EventIndex] {
        let start = self.starts.get(at).copied().unwrap_or(0);
        let end = self.starts.get(at + 1).copied().unwrap_or(start);
        self.items.get(start..end).unwrap_or_default()
    }

    fn reversed(&self) -> Lists {
        let count = self.starts.len().saturating_sub(1);
        let mut starts = vec![0usize; count + 1];
        for item in &self.items {
            if let Some(slot) = starts.get_mut(item.index() + 1) {
                *slot += 1;
            }
        }
        for at in 1..starts.len() {
            let before = starts.get(at - 1).copied().unwrap_or(0);
            if let Some(slot) = starts.get_mut(at) {
                *slot += before;
            }
        }
        let mut items = vec![EventIndex::ZERO; self.items.len()];
        let mut filled = starts.clone();
        for at in 0..count {
            for item in self.get(at) {
                if let Some(slot) = filled.get_mut(item.index())
                    && let Some(entry) = items.get_mut(*slot)
                {
                    *entry = EventIndex::from_index(at);
                    *slot += 1;
                }
            }
        }
        Lists { starts, items }
    }
}

impl Order {
    pub(crate) fn forget_causes(&mut self) {
        self.causes = Lists::default();
    }

    pub(crate) fn causes(&self, at: usize) -> &[EventIndex] {
        self.causes.get(at)
    }

    pub(crate) fn shared_frontier(&self, journal: SettledJournal<'_>) -> bool {
        self.pending.is_empty()
            && journal.quarantined().is_empty()
            && u32::try_from(journal.events().len()).is_ok()
    }

    pub(crate) fn with_frontier(journal: SettledJournal<'_>) -> (Self, Vec<EventId>) {
        let events = journal.events();
        if journal.quarantined().is_empty() && events.values().all(|e| e.deps().is_empty()) {
            // With no edges the ready queue and both frontiers contain every event.
            let mut ready: Vec<_> = events.keys().copied().zip(0..).collect();
            ready.sort_unstable();
            let (heads, ordered) = ready.into_iter().unzip();
            let order = Order {
                ordered,
                pending: Vec::new(),
                loose: false,
                causes: Lists::default(),
            };
            return (order, heads);
        }
        let (order, dependents) = Self::of(journal);
        if !order.shared_frontier(journal) {
            drop(dependents);
            let heads = journal.placed_frontier(&order.ordered);
            return (order, heads);
        }
        // Every dependent counts. Equal offsets delimit an empty reverse row.
        let mut heads: Vec<_> = dependents
            .starts
            .windows(2)
            .enumerate()
            .filter(|(_, row)| row[0] == row[1])
            .filter_map(|(at, _)| events.get_index(at).map(|(id, _)| *id))
            .collect();
        heads.sort_unstable();
        (order, heads)
    }

    fn of(journal: SettledJournal<'_>) -> (Self, Lists) {
        let events = journal.events();
        let count = events.len();
        let mut waiting = vec![0i64; count];
        let mut causes = Lists {
            starts: Vec::with_capacity(count + 1),
            items: Vec::with_capacity(count),
        };
        let mut ready = BinaryHeap::new();
        let unheld = |dep: &&EventId| !events.contains_key(*dep);
        let mut loose = (journal.quarantined().iter()).any(|(id, variants)| {
            match journal
                .event(*id)
                .map(Event::deps)
                .filter(|deps| !deps.is_empty())
            {
                Some(deps) => deps.iter().any(|dep| unheld(&dep)),
                None => (variants.first().map(Event::deps).unwrap_or_default().iter())
                    .filter(unheld)
                    .any(|dep| variants.iter().all(|variant| variant.deps().contains(dep))),
            }
        });
        let mut recent = Recent::new(journal.order().len());
        let quarantined = journal.quarantined();
        for (index, event) in events.values().enumerate() {
            causes.starts.push(causes.items.len());
            let settled;
            let deps = if !quarantined.is_empty() && quarantined.contains_key(&event.id()) {
                settled = settled_deps(journal, event);
                &settled[..]
            } else {
                event.deps()
            };
            if let Some(count) = waiting.get_mut(index) {
                *count = i64::try_from(deps.len()).unwrap_or(i64::MAX);
            }
            let prior = recent.prior(event, index);
            if deps.is_empty() {
                ready.push(Reverse((event.id(), index)));
            } else {
                recent.extend(events, deps, prior, &mut causes.items);
            }
        }
        causes.starts.push(causes.items.len());
        let dependents = causes.reversed();
        let mut ordered = Vec::with_capacity(count);
        let mut applied = vec![false; count];
        loop {
            while let Some(Reverse((_, index))) = ready.pop() {
                ordered.push(index);
                if let Some(flag) = applied.get_mut(index) {
                    *flag = true;
                }
                for &child in dependents.get(index) {
                    let child = child.index();
                    let Some(count) = waiting.get_mut(child) else {
                        continue;
                    };
                    *count -= 1;
                    if *count == 0
                        && let Some((child_id, _)) = events.get_index(child)
                    {
                        ready.push(Reverse((*child_id, child)));
                    }
                }
            }
            let stuck: Vec<usize> = journal
                .quarantined()
                .keys()
                .filter_map(|id| events.get_index_of(id))
                .filter(|at| {
                    !applied.get(*at).copied().unwrap_or(true)
                        && waiting.get(*at).is_some_and(|w| *w > 0)
                })
                .collect();
            if stuck.is_empty() {
                break;
            }
            loose = true;
            for at in stuck {
                if let (Some(count), Some((id, _))) = (waiting.get_mut(at), events.get_index(at)) {
                    *count = 0;
                    ready.push(Reverse((*id, at)));
                }
            }
        }
        let pending = (0..count)
            .filter(|at| !applied.get(*at).copied().unwrap_or(false))
            .collect();
        let order = Order {
            ordered,
            pending,
            loose,
            causes,
        };
        (order, dependents)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    #[test]
    fn interned_writers_reuse_slots_across_interleaved_events() {
        let writers: [Arc<str>; 2] = [Arc::from("0000000a"), Arc::from("0000000b")];
        let mut events = IndexMap::new();
        for n in 0..64 {
            let id = EventId::from_u128(n);
            let writer = Arc::clone(&writers[n as usize % writers.len()]);
            events.insert(id, Event::applied(id, Box::default(), writer, None));
        }
        let mut steady = Recent::new(writers.len());
        let mut steady_out = Vec::new();
        for (i, event) in events.values().enumerate() {
            let prior = steady.prior(event, i);
            if i < writers.len() {
                assert_eq!(prior, Some(i.saturating_sub(1)));
            } else {
                let own_prev = i - writers.len();
                assert_eq!(prior, Some(own_prev));
                let dep = EventId::from_u128(own_prev as u128);
                steady.extend(&events, &[dep], prior, &mut steady_out);
                assert_eq!(steady_out.last(), Some(&EventIndex::from_index(own_prev)));
                assert_eq!(steady.misses, 0);
            }
        }
        assert_eq!(steady.next, writers.len());
    }

    #[test]
    fn frequent_cross_writer_dependencies_recover_on_hits_and_stop_at_limit() {
        let writer: Arc<str> = Arc::from("0000000a");
        let events: IndexMap<_, _> = (0..64)
            .map(|n| {
                let id = EventId::from_u128(n);
                (
                    id,
                    Event::applied(id, Box::default(), Arc::clone(&writer), None),
                )
            })
            .collect();
        let mut recent = Recent::new(1);
        let mut actual = Vec::new();
        let mut expected = Vec::new();
        let mut saw_decay = false;
        let mut cutoff = None;
        for (i, event) in events.values().enumerate() {
            let dep = EventId::from_u128(if i % 4 == 1 { i as u128 - 1 } else { 63 });
            let before = recent.misses;
            let prior = recent.prior(event, i);
            if prior.is_none() {
                cutoff.get_or_insert(i);
            } else if i > 0 {
                assert_eq!(prior, Some(i - 1));
                assert_eq!(recent.next, 1);
            }
            recent.extend(&events, &[dep], prior, &mut actual);
            if prior.is_some() && i % 4 == 1 && before > 0 {
                assert_eq!(recent.misses, before - 1);
                saw_decay = true;
            }
            expected.push(EventIndex::from_index(events.get_index_of(&dep).unwrap()));
            assert_eq!(actual, expected);
        }
        assert!(saw_decay);
        assert_eq!(cutoff, Some(16));
        assert_eq!(recent.misses, MISS_LIMIT);
        let mut wide = Recent::new(RECENT_WRITERS + 1);
        assert!(wide.prior(events.values().next().unwrap(), 0).is_none());
    }

    #[test]
    fn recent_positions_resolve_exactly_after_eviction_and_on_missing_or_mismatched_ids() {
        let mut events = IndexMap::new();
        for n in 0..96 {
            let id = EventId::from_u128(n * 7 % 96);
            events.insert(id, Event::applied(id, Box::default(), "a".into(), None));
        }
        let mut recent = Recent::default();
        for n in 0..96 {
            let id = EventId::from_u128(n << 64 | n);
            events.insert(id, Event::applied(id, Box::default(), "a".into(), None));
        }
        let writers: Vec<_> = (0..13).map(|i| format!("{i:08x}")).collect();
        for (i, writer) in writers.iter().enumerate() {
            recent.remember(writer, i);
            assert_eq!(recent.remember(writer, i + 1), i);
        }
        for at in 0..events.len() {
            let prior = recent.remember(&writers[at % writers.len()], at);
            for n in 0..128 {
                for key in [EventId::from_u128(n), EventId::from_u128(n << 64 | n)] {
                    assert_eq!(resolve_at(&events, &key, prior), events.get_index_of(&key));
                }
            }
        }
    }
}
