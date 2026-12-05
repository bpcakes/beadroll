use beadroll_core::id::EventId;

use super::attempt::Route;

#[derive(Debug)]
pub(super) struct Heads {
    ids: Vec<EventId>,
    attempted: bool,
}

impl Heads {
    pub(super) fn new(frontier: Vec<EventId>) -> Heads {
        Heads {
            ids: frontier,
            attempted: false,
        }
    }

    pub(super) fn ids(&self) -> &[EventId] {
        &self.ids
    }

    pub(super) fn admits(&self, route: Route) -> bool {
        route == Route::Attempt || !self.attempted
    }

    pub(super) fn emitted(&mut self, id: EventId, route: Route) {
        self.ids = vec![id];
        self.attempted |= route == Route::Attempt;
    }
}
