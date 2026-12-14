mod cursor;

use crate::id::EventId;
use crate::journal::SettledJournal;
use crate::order::Order;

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
    journal.placed_frontier(&Order::of(journal).ordered)
}

pub fn unseen(journal: SettledJournal<'_>, window: Window<'_>) -> Unseen {
    let ordered = Order::of(journal).ordered;
    let seen = match window {
        Window::After(frontier) => below(journal, frontier),
        Window::Since(_) | Window::All => Vec::new(),
    };
    let mut events = Vec::new();
    let mut earlier = 0;
    let mut placed = Vec::with_capacity(ordered.len());
    for &at in &ordered {
        let Some((id, event)) = journal.events().get_index(at) else {
            continue;
        };
        placed.push(*id);
        if seen.get(at).copied().unwrap_or(false) || event.op_name() == "init" {
            continue;
        }
        match window {
            Window::Since(millis) if id.millis() < millis => earlier += 1,
            _ => events.push(*id),
        }
    }
    let heads = journal.placed_frontier(&ordered);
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

#[cfg(test)]
mod tests;
