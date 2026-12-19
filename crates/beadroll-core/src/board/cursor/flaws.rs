use std::cell::OnceCell;
use std::collections::BTreeMap;

use super::baseline::{ValidatedCoverage, digest_sorted_ids};
use super::{BoardCaller, asks};
use crate::board::ancestry::PlacedKind;
use crate::board::digest::Digest128;
use crate::board::state::BoardProjection;
use crate::id::EventId;

pub fn resolve_flaw_thread(
    projection: &BoardProjection,
    target: Option<EventId>,
) -> Option<EventId> {
    let target = target?;
    if projection.threads().contains_key(&target) {
        return Some(target);
    }
    projection.message(target).map(|msg| msg.thread_uid)
}

pub(super) struct FlawIndex<'a> {
    pub(super) projection: &'a BoardProjection,
    by_thread: OnceCell<BTreeMap<Option<EventId>, Vec<EventId>>>,
}

impl<'a> FlawIndex<'a> {
    pub(super) fn new(projection: &'a BoardProjection) -> Self {
        Self {
            projection,
            by_thread: OnceCell::new(),
        }
    }

    pub(super) fn ids(&self, thread: Option<EventId>) -> impl Iterator<Item = EventId> + '_ {
        let groups = self.by_thread.get_or_init(|| {
            let mut groups = BTreeMap::<_, Vec<_>>::new();
            for (id, event) in self.projection.ancestry().placed_events() {
                if let PlacedKind::Flaw { target } = event.kind {
                    let owner = resolve_flaw_thread(self.projection, target);
                    groups.entry(owner).or_default().push(id);
                }
            }
            groups
        });
        groups.get(&thread).into_iter().flatten().copied()
    }

    pub(super) fn digest_thread_unknowns(
        &self,
        coverage: &ValidatedCoverage,
        thread_uid: EventId,
        caller: &BoardCaller,
    ) -> Digest128 {
        let ancestry = self.projection.ancestry();
        let hidden = self
            .projection
            .thread(thread_uid)
            .into_iter()
            .flat_map(|thread| asks::hidden_asks(self.projection, thread, caller))
            .map(|op| op.event_id);
        let mut ids: Vec<_> = self
            .ids(Some(thread_uid))
            .chain(hidden)
            .filter(|&id| coverage.covers_by_thread_only(ancestry, thread_uid, id))
            .collect();
        ids.sort_unstable();
        digest_sorted_ids(b"beadroll-board-deferred-unknown-v1", &ids)
    }

    pub(super) fn digest_unassigned(&self, coverage: &ValidatedCoverage) -> Digest128 {
        let mut ids: Vec<_> = self
            .ids(None)
            .filter(|&id| coverage.any_thread_head_covers_only(self.projection.ancestry(), id))
            .collect();
        ids.sort_unstable();
        digest_sorted_ids(b"beadroll-board-unassigned-unknown-v1", &ids)
    }
}
