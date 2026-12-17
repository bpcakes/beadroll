use std::cmp::Reverse;
use std::collections::{BTreeSet, BinaryHeap};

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

#[cold]
fn release_stuck(
    journal: SettledJournal<'_>,
    applied: &[bool],
    waiting: &mut [i64],
    ready: &mut BinaryHeap<Reverse<(EventId, usize)>>,
) -> bool {
    let events = journal.events();
    let stuck: Vec<usize> = journal
        .quarantined()
        .keys()
        .filter_map(|id| events.get_index_of(id))
        .filter(|at| {
            !applied.get(*at).copied().unwrap_or(true) && waiting.get(*at).is_some_and(|w| *w > 0)
        })
        .collect();
    if stuck.is_empty() {
        return false;
    }
    for at in stuck {
        if let (Some(count), Some((id, _))) = (waiting.get_mut(at), events.get_index(at)) {
            *count = 0;
            ready.push(Reverse((*id, at)));
        }
    }
    true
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

impl Lists {
    fn get(&self, at: usize) -> &[EventIndex] {
        let start = self.starts.get(at).copied().unwrap_or(0);
        let end = self.starts.get(at + 1).copied().unwrap_or(start);
        self.items.get(start..end).unwrap_or_default()
    }

    #[cold]
    fn placed_heads(&self, journal: SettledJournal<'_>, ordered: &[usize]) -> Vec<EventId> {
        if ordered.is_empty() {
            return Vec::new();
        }
        if !Order::exact_causes(journal) {
            return journal.placed_frontier(ordered);
        }
        // A pending child cannot hide its parent from the placed frontier.
        let placed = ordered.iter().copied();
        let parents = placed.clone().flat_map(|at| self.get(at));
        journal.heads_at(placed, parents.map(|at| at.index()))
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

    fn exact_causes(journal: SettledJournal<'_>) -> bool {
        journal.quarantined().is_empty() && u32::try_from(journal.events().len()).is_ok()
    }

    pub(crate) fn shared_frontier(&self, journal: SettledJournal<'_>) -> bool {
        self.pending.is_empty() && Self::exact_causes(journal)
    }

    pub(crate) fn all_heads(&self, journal: SettledJournal<'_>) -> Vec<EventId> {
        if !Self::exact_causes(journal) {
            return journal.frontier();
        }
        let parents = self.causes.items.iter().map(|at| at.index());
        journal.heads_at(0..journal.events().len(), parents)
    }

    pub(crate) fn with_frontier(journal: SettledJournal<'_>) -> (Self, Vec<EventId>) {
        let (order, dependents) = Self::of(journal);
        let events = journal.events();
        if !order.shared_frontier(journal) {
            drop(dependents);
            let heads = order.causes.placed_heads(journal, &order.ordered);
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
        for (index, event) in events.values().enumerate() {
            causes.starts.push(causes.items.len());
            let listed = journal.quarantined().contains_key(&event.id());
            let deps = if listed {
                settled_deps(journal, event)
            } else {
                Vec::new()
            };
            let deps = if listed { &deps[..] } else { event.deps() };
            if let Some(count) = waiting.get_mut(index) {
                *count = i64::try_from(deps.len()).unwrap_or(i64::MAX);
            }
            let held = deps.iter().filter_map(|dep| events.get_index_of(dep));
            causes.items.extend(held.map(EventIndex::from_index));
            if deps.is_empty() {
                ready.push(Reverse((event.id(), index)));
            }
        }
        causes.starts.push(causes.items.len());
        if ready.is_empty() && count != 0 && journal.quarantined().is_empty() {
            // Nothing can start. Neither scheduling nor the placed frontier needs reverse rows.
            let order = Self {
                ordered: Vec::new(),
                pending: (0..count).collect(),
                loose,
                causes,
            };
            return (order, Lists::default());
        }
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
            if journal.quarantined().is_empty()
                || !release_stuck(journal, &applied, &mut waiting, &mut ready)
            {
                break;
            }
            loose = true;
        }
        let pending = if applied.contains(&false) {
            applied
                .iter()
                .enumerate()
                .filter_map(|(at, &seen)| (!seen).then_some(at))
                .collect()
        } else {
            Vec::new()
        };
        let order = Order {
            ordered,
            pending,
            loose,
            causes,
        };
        (order, dependents)
    }
}
