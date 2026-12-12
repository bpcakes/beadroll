use beadroll_core::id::EventId;
use beadroll_core::journal::JournalOrder;

#[derive(Debug)]
pub(super) struct Heads {
    ids: Vec<EventId>,
    order: JournalOrder,
}

impl Heads {
    pub(super) fn new(frontier: Vec<EventId>) -> Heads {
        Heads {
            ids: frontier,
            order: JournalOrder::Sequenced,
        }
    }

    pub(super) fn ids(&self) -> &[EventId] {
        &self.ids
    }

    pub(super) fn admits(&self, order: JournalOrder) -> bool {
        order >= self.order
    }

    pub(super) fn emitted(&mut self, id: EventId, order: JournalOrder) {
        self.ids = vec![id];
        self.order = order;
    }
}
