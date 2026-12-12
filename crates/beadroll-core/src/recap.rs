mod cursor;

use crate::id::EventId;
use crate::journal::SettledJournal;
use crate::order::causal_order;

pub use cursor::{CursorError, decode_cursor, encode_cursor};

#[derive(Clone, Copy, Debug)]
pub enum Window<'a> {
    After(&'a [EventId]),
    Since(u64),
    All,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unseen {
    pub events: Vec<EventId>,
    pub earlier: u64,
    pub frontier: Vec<EventId>,
    pub placed: Vec<EventId>,
}

pub fn placed_frontier(journal: SettledJournal<'_>) -> Vec<EventId> {
    let order = crate::order::Order::of(journal);
    frontier_indices(journal, &order.ordered)
}

pub(crate) fn frontier_indices(journal: SettledJournal<'_>, ordered: &[usize]) -> Vec<EventId> {
    let events = journal.events();
    let mut built_on = vec![false; events.len()];
    for &at in ordered {
        let Some((id, event)) = events.get_index(at) else {
            continue;
        };
        if journal.quarantined().contains_key(id) {
            continue;
        }
        for dep_at in event
            .deps()
            .iter()
            .filter_map(|dep| events.get_index_of(dep))
        {
            if let Some(flag) = built_on.get_mut(dep_at) {
                *flag = true;
            }
        }
    }
    let mut heads: Vec<EventId> = ordered
        .iter()
        .copied()
        .filter(|&at| !built_on.get(at).copied().unwrap_or(true))
        .filter_map(|at| events.get_index(at).map(|(id, _)| *id))
        .collect();
    heads.sort_unstable();
    heads
}

pub fn unseen(journal: SettledJournal<'_>, window: Window<'_>) -> Unseen {
    let (ordered, _) = causal_order(journal);
    let seen = match window {
        Window::After(frontier) => below(journal, frontier),
        Window::Since(_) | Window::All => Vec::new(),
    };
    let mut events = Vec::new();
    let mut earlier = 0;
    for id in &ordered {
        let Some((at, _, event)) = journal.events().get_full(id) else {
            continue;
        };
        if seen.get(at).copied().unwrap_or(false) || event.op_name() == "init" {
            continue;
        }
        match window {
            Window::Since(millis) if id.millis() < millis => earlier += 1,
            _ => events.push(*id),
        }
    }
    let heads = frontier(journal, &ordered);
    let mut placed = ordered;
    placed.sort_unstable();
    Unseen {
        events,
        earlier,
        frontier: heads,
        placed,
    }
}

pub fn joined(frontier: &[EventId], placed: &[EventId], other: &[EventId]) -> Vec<EventId> {
    let unplaced = (other.iter()).filter(|id| placed.binary_search(id).is_err());
    let mut joined: Vec<EventId> = frontier.iter().chain(unplaced).copied().collect();
    joined.sort_unstable();
    joined.dedup();
    joined
}

fn below(journal: SettledJournal<'_>, frontier: &[EventId]) -> Vec<bool> {
    let events = journal.events();
    let mut seen = vec![false; events.len()];
    let mut next: Vec<usize> = (frontier.iter())
        .filter_map(|id| events.get_index_of(id))
        .collect();
    while let Some(at) = next.pop() {
        match seen.get_mut(at) {
            Some(flag) if !*flag => *flag = true,
            _ => continue,
        }
        let Some((id, event)) = events.get_index(at) else {
            continue;
        };
        if !journal.quarantined().contains_key(id) {
            next.extend(
                event
                    .deps()
                    .iter()
                    .filter_map(|dep| events.get_index_of(dep)),
            );
        }
    }
    seen
}

fn frontier(journal: SettledJournal<'_>, ordered: &[EventId]) -> Vec<EventId> {
    let events = journal.events();
    let mut built_on = vec![false; events.len()];
    for id in ordered {
        let Some(event) = events.get(id) else {
            continue;
        };
        if journal.quarantined().contains_key(id) {
            continue;
        }
        for at in event
            .deps()
            .iter()
            .filter_map(|dep| events.get_index_of(dep))
        {
            if let Some(flag) = built_on.get_mut(at) {
                *flag = true;
            }
        }
    }
    let mut heads: Vec<EventId> = (ordered.iter().copied())
        .filter(|id| {
            let at = events.get_index_of(id);
            at.is_some_and(|at| !built_on.get(at).copied().unwrap_or(true))
        })
        .collect();
    heads.sort_unstable();
    heads
}

#[cfg(test)]
mod tests;
