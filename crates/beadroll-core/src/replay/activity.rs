use std::ptr;

use crate::id::EventId;
use crate::journal::Event;
use crate::json::Value;
use crate::state::{Place, State, ThreadKey, actor_label};

#[derive(Default)]
pub(super) struct Activity<'a> {
    recent: [Option<Slot<'a>>; 8],
}

struct Slot<'a> {
    replica: &'a str,
    actor: Option<&'a Value>,
    label: String,
    thread_at: usize,
    owner_at: usize,
}

impl<'a> Activity<'a> {
    pub(super) fn record(
        &mut self,
        st: &mut State,
        trace: &'a Event,
        id: EventId,
        place: Place,
    ) -> &str {
        &self.slot(st, trace, id, place).label
    }

    pub(super) fn record_index(
        &mut self,
        st: &mut State,
        trace: &'a Event,
        id: EventId,
        place: Place,
    ) -> usize {
        self.slot(st, trace, id, place).owner_at
    }

    fn slot(&mut self, st: &mut State, trace: &'a Event, id: EventId, place: Place) -> &Slot<'a> {
        let chain = match place {
            Place::Sequenced(chain, _) | Place::Linked(chain, _) => chain.index(),
            Place::Nowhere => 0,
        };
        let bucket = chain % self.recent.len();
        let row = &mut self.recent[bucket];
        let Some(slot) = row else {
            return row.insert(Slot::record(st, trace, id));
        };
        if !slot.matches(trace) || !slot.update(st, id) {
            *slot = Slot::record(st, trace, id);
        }
        slot
    }
}

impl<'a> Slot<'a> {
    fn matches(&self, trace: &Event) -> bool {
        ptr::eq(self.replica, trace.replica())
            && match (self.actor, trace.actor()) {
                (Some(a), Some(b)) => ptr::eq(a, b),
                (None, None) => true,
                _ => false,
            }
    }

    // Both maps only insert or update during a batch, so their indices stay valid.
    fn update(&self, st: &mut State, id: EventId) -> bool {
        let (Some((_, thread)), Some((_, owner))) = (
            st.last_by_thread.get_index_mut(self.thread_at),
            st.last_by_owner.get_index_mut(self.owner_at),
        ) else {
            return false;
        };
        *thread = id;
        *owner = (*owner).max(id);
        true
    }

    fn record(st: &mut State, trace: &'a Event, id: EventId) -> Self {
        let actor = trace.actor();
        let label = actor_label(actor, trace.replica());
        let named = |key: &str| {
            (actor.and_then(|actor| actor.get(key)))
                .and_then(Value::as_str)
                .map(str::to_owned)
        };
        let key = ThreadKey {
            machine: trace.replica().to_owned(),
            agent: named("agent"),
            thread: named("thread"),
        };
        let (thread_at, _) = st.last_by_thread.insert_full(key, id);
        let owner = st.last_by_owner.entry(label.clone());
        let owner_at = owner.index();
        owner
            .and_modify(|prev| *prev = (*prev).max(id))
            .or_insert(id);
        Self {
            replica: trace.replica(),
            actor,
            label,
            thread_at,
            owner_at,
        }
    }
}

#[cfg(test)]
mod tests;
