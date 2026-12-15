use std::sync::Arc;

use super::WorkTip;
use crate::id::EventId;
use crate::json::Value;
use crate::state::{ClaimKind, Knowledge};

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct PlacedTip {
    pub(crate) event: EventId,
    pub(crate) place: Arc<Value>,
}

impl PlacedTip {
    pub(crate) fn new(event: EventId, place: Option<&Arc<Value>>) -> Option<Self> {
        Some(Self {
            event,
            place: valid_work_tip(place)?,
        })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ReleasedWork {
    pub(crate) event: EventId,
    pub(crate) claim: EventId,
    pub(crate) kind: ClaimKind,
    pub(crate) owner: Arc<str>,
    pub(crate) tip: Option<PlacedTip>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct IssueWork {
    pub(crate) confirmed: Option<PlacedTip>,
    pub(crate) provisional: Vec<(EventId, PlacedTip)>,
    pub(crate) confirmed_claim: Option<EventId>,
    pub(crate) confirmed_endings: Vec<EventId>,
    pub(crate) released: Vec<ReleasedWork>,
}

fn valid_work_tip(place: Option<&Arc<Value>>) -> Option<Arc<Value>> {
    place
        .filter(|place| WorkTip::of(place).is_some())
        .map(Arc::clone)
}

fn advance_placed_same_branch(existing: &mut PlacedTip, place: Option<&Arc<Value>>) {
    let Some(current) = WorkTip::of(&existing.place).and_then(|tip| tip.branch) else {
        return;
    };
    let Some(next) = valid_work_tip(place) else {
        return;
    };
    if WorkTip::of(&next).and_then(|tip| tip.branch) == Some(current) {
        existing.place = next;
    }
}

impl IssueWork {
    pub(crate) fn causal_events(&self) -> impl Iterator<Item = EventId> + '_ {
        self.confirmed
            .iter()
            .map(|tip| tip.event)
            .chain(
                self.provisional
                    .iter()
                    .flat_map(|(claim_id, tip)| [*claim_id, tip.event]),
            )
            .chain(self.confirmed_claim)
            .chain(self.confirmed_endings.iter().copied())
            .chain(self.released.iter().flat_map(|released| {
                [
                    Some(released.event),
                    Some(released.claim),
                    released.tip.as_ref().map(|tip| tip.event),
                ]
                .into_iter()
                .flatten()
            }))
    }

    pub(crate) fn start_confirmed(&mut self, claim_id: EventId, place: Option<&Arc<Value>>) {
        self.confirmed = PlacedTip::new(claim_id, place);
        self.confirmed_claim = Some(claim_id);
        self.confirmed_endings.clear();
        self.released.clear();
    }

    pub(crate) fn record_confirmed(&mut self, event: EventId, place: Option<&Arc<Value>>) {
        if let Some(tip) = PlacedTip::new(event, place) {
            self.confirmed = Some(tip);
        }
    }

    pub(crate) fn advance_confirmed_same_branch(&mut self, place: Option<&Arc<Value>>) {
        if let Some(existing) = &mut self.confirmed {
            advance_placed_same_branch(existing, place);
        }
    }

    pub(crate) fn take_confirmed(&mut self) -> Option<PlacedTip> {
        self.confirmed.take()
    }

    pub(crate) fn clear_confirmed(&mut self) {
        self.confirmed = None;
    }

    pub(crate) fn record_confirmed_ending(
        &mut self,
        ending_id: EventId,
        mut seen: impl FnMut(EventId) -> bool,
    ) {
        let Some(claim) = self.confirmed_claim else {
            return;
        };
        if !seen(claim) || self.confirmed_endings.iter().any(|&prior| seen(prior)) {
            return;
        }
        if let Err(at) = self.confirmed_endings.binary_search(&ending_id) {
            self.confirmed_endings.insert(at, ending_id);
        }
    }

    pub(crate) fn record_provisional(
        &mut self,
        claim_id: EventId,
        event: EventId,
        place: Option<&Arc<Value>>,
    ) {
        let Some(tip) = PlacedTip::new(event, place) else {
            return;
        };
        match self
            .provisional
            .binary_search_by_key(&claim_id, |(id, _)| *id)
        {
            Ok(at) => {
                if let Some((_, existing)) = self.provisional.get_mut(at) {
                    *existing = tip;
                }
            }
            Err(at) => self.provisional.insert(at, (claim_id, tip)),
        }
    }

    pub(crate) fn advance_provisional_same_branch(
        &mut self,
        claim_id: EventId,
        place: Option<&Arc<Value>>,
    ) {
        let Ok(at) = self
            .provisional
            .binary_search_by_key(&claim_id, |(id, _)| *id)
        else {
            return;
        };
        if let Some((_, existing)) = self.provisional.get_mut(at) {
            advance_placed_same_branch(existing, place);
        }
    }

    pub(crate) fn take_provisional(&mut self, claim_id: EventId) -> Option<PlacedTip> {
        let Ok(at) = self
            .provisional
            .binary_search_by_key(&claim_id, |(id, _)| *id)
        else {
            return None;
        };
        Some(self.provisional.remove(at).1)
    }

    pub(crate) fn clear_provisional_where(&mut self, mut drop_if: impl FnMut(EventId) -> bool) {
        self.provisional.retain(|(id, _)| !drop_if(*id));
    }

    pub(crate) fn release_confirmed(
        &mut self,
        release_id: EventId,
        claim_id: EventId,
        owner: Arc<str>,
        tip: Option<PlacedTip>,
    ) {
        self.released.clear();
        self.released.push(ReleasedWork {
            event: release_id,
            claim: claim_id,
            kind: ClaimKind::Confirmed,
            owner,
            tip,
        });
    }

    pub(crate) fn release_provisional(
        &mut self,
        release_id: EventId,
        claim_id: EventId,
        claim_ids: &[EventId],
        owner: Arc<str>,
        tip: Option<PlacedTip>,
        k: &Knowledge,
    ) {
        if self.confirmed_claim.is_some()
            && !self
                .confirmed_endings
                .iter()
                .any(|&ending| claim_ids.iter().any(|&id| k.saw(id, ending)))
        {
            return;
        }
        self.released
            .retain(|old| !claim_ids.iter().any(|id| k.saw(*id, old.event)));
        let entry = ReleasedWork {
            event: release_id,
            claim: claim_id,
            kind: ClaimKind::Provisional,
            owner,
            tip,
        };
        match self
            .released
            .binary_search_by_key(&release_id, |item| item.event)
        {
            Ok(at) => {
                if let Some(slot) = self.released.get_mut(at) {
                    *slot = entry;
                }
            }
            Err(at) => self.released.insert(at, entry),
        }
    }

    pub(crate) fn record_released_if_owner(
        &mut self,
        event: EventId,
        who: &str,
        place: Option<&Arc<Value>>,
        mut seen: impl FnMut(EventId) -> bool,
    ) {
        let Some(tip) = PlacedTip::new(event, place) else {
            return;
        };
        for released in &mut self.released {
            if *released.owner == *who && seen(released.event) {
                released.tip = Some(tip.clone());
            }
        }
    }

    pub(crate) fn advance_released_same_branch(
        &mut self,
        who: &str,
        place: Option<&Arc<Value>>,
        mut seen: impl FnMut(EventId) -> bool,
    ) {
        for released in &mut self.released {
            if *released.owner == *who
                && seen(released.event)
                && let Some(existing) = &mut released.tip
            {
                advance_placed_same_branch(existing, place);
            }
        }
    }

    pub(crate) fn clear_released_on_close(&mut self, mut seen: impl FnMut(EventId) -> bool) {
        self.released
            .retain(|released| !seen(released.event) && !seen(released.claim));
    }

    pub(crate) fn clear_on_reopen(&mut self, mut seen: impl FnMut(EventId) -> bool) {
        if self.confirmed.as_ref().is_some_and(|tip| seen(tip.event)) {
            self.confirmed = None;
        }
        self.provisional.retain(|(_, tip)| !seen(tip.event));
        self.released.retain(|released| {
            !seen(released.event)
                && !(released.kind == ClaimKind::Confirmed && seen(released.claim))
        });
        for released in &mut self.released {
            if released.tip.as_ref().is_some_and(|tip| seen(tip.event)) {
                released.tip = None;
            }
        }
    }

    pub(crate) fn provisional_place(&self, claim_id: EventId) -> Option<&Value> {
        let at = self
            .provisional
            .binary_search_by_key(&claim_id, |(id, _)| *id)
            .ok()?;
        self.provisional.get(at).map(|(_, tip)| tip.place.as_ref())
    }
}
