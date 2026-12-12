use crate::id::EventId;
use crate::journal::{Event, Journal, SettledJournal};
use crate::recap::{self, Unseen, Window};
use crate::replay::replay_snapshot;
use crate::state::{FullKnowledge, HydratedState, Issue, KeySpace, State};

/// ```compile_fail,E0451
/// use beadroll_core::{journal::Journal, state::State, snapshot::Snapshot};
/// fn pair(journal: Journal, state: State) -> Snapshot { Snapshot { journal, state } }
/// ```
#[derive(Clone, Debug)]
pub struct Snapshot {
    journal: Journal,
    state: State,
}

impl Snapshot {
    pub fn from_journal(mut journal: Journal) -> Result<Self, KeySpace> {
        journal.settle();
        let state = replay_snapshot(&journal)?;
        Ok(Self { journal, state })
    }

    pub fn journal(&self) -> SettledJournal<'_> {
        SettledJournal::new(&self.journal)
    }

    pub fn state(&self) -> HydratedState<'_> {
        HydratedState::replayed(&self.state)
    }

    pub fn knowledge(&self) -> FullKnowledge<'_> {
        FullKnowledge::replayed(&self.state)
    }

    pub fn event(&self, id: EventId) -> Option<SnapshotEvent<'_>> {
        self.journal().event(id).map(|event| SnapshotEvent {
            snapshot: self,
            event,
        })
    }

    pub fn recap(&self, window: Window<'_>) -> Recap<'_> {
        Recap {
            snapshot: self,
            unseen: recap::unseen(self.journal(), window),
        }
    }

    pub fn epic_events(&self, epic: EventId, window: &[EventId]) -> Result<Vec<EventId>, KeySpace> {
        crate::replay::epic_events(&self.journal, epic, window)
    }
}

#[derive(Clone, Copy, Debug)]
pub struct SnapshotEvent<'a> {
    snapshot: &'a Snapshot,
    event: &'a Event,
}

impl<'a> SnapshotEvent<'a> {
    pub fn event(self) -> &'a Event {
        self.event
    }

    pub fn issue(self) -> Option<&'a Issue> {
        self.event
            .issue()
            .and_then(|to| self.snapshot.state.target(to))
    }

    pub fn state(self) -> HydratedState<'a> {
        self.snapshot.state()
    }

    pub fn quarantined(self) -> bool {
        self.snapshot
            .journal()
            .quarantined()
            .contains_key(&self.event.id())
    }
}

#[derive(Clone, Debug)]
pub struct Recap<'a> {
    snapshot: &'a Snapshot,
    unseen: Unseen,
}

impl<'a> Recap<'a> {
    pub fn snapshot(&self) -> &'a Snapshot {
        self.snapshot
    }

    pub fn events(&self) -> impl Iterator<Item = SnapshotEvent<'a>> + '_ {
        self.unseen
            .events
            .iter()
            .filter_map(|id| self.snapshot.event(*id))
    }

    pub fn placed(&self) -> impl Iterator<Item = SnapshotEvent<'a>> + '_ {
        self.unseen
            .placed
            .iter()
            .filter_map(|id| self.snapshot.event(*id))
    }

    pub fn pending(&self) -> impl Iterator<Item = SnapshotEvent<'a>> + '_ {
        self.snapshot
            .journal()
            .events()
            .keys()
            .filter(|id| self.unseen.placed.binary_search(id).is_err())
            .filter_map(|id| self.snapshot.event(*id))
    }

    pub fn event_ids(&self) -> &[EventId] {
        &self.unseen.events
    }

    pub fn placed_ids(&self) -> &[EventId] {
        &self.unseen.placed
    }

    pub fn frontier(&self) -> &[EventId] {
        &self.unseen.frontier
    }

    pub fn earlier(&self) -> u64 {
        self.unseen.earlier
    }

    pub fn joined(&self, other: &[EventId]) -> Vec<EventId> {
        recap::joined(self.frontier(), self.placed_ids(), other)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::journal::JournalOrder;
    use crate::json::{Object, Value};
    use crate::projection::tests::hostile::event;

    #[test]
    fn the_journal_and_its_replayed_state_share_event_causes() {
        let mut journal = Journal::new();
        let mut create = Object::new();
        create.insert("key".into(), Value::from("ex-one"));
        for value in [
            event(1, "r", &[], "init", 1, Object::new()),
            event(2, "r", &[1], "create", 2, create),
        ] {
            journal.add(value, "r", "segment", JournalOrder::Sequenced);
        }
        let snapshot = Snapshot::from_journal(journal).unwrap();
        let id = snapshot.knowledge().events().last().unwrap();
        let original = snapshot.event(id).unwrap().event();
        assert_eq!(original.op_name(), "create");
        assert_eq!(original.deps().len(), 1);
        let retained = &snapshot.state.knowledge.events[&id];
        assert!(std::ptr::eq(original.deps(), retained.deps()));
    }
}
