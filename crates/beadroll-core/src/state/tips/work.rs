use std::sync::Arc;

use super::{Tip, WorkTip};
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
        TipUpdate::record(event, place)?.replacement(None)
    }
}

#[derive(Clone, Copy)]
pub(crate) enum TipUpdate<'a> {
    Record(EventId, &'a Arc<Value>),
    AdvanceSameBranch(&'a str, &'a Arc<Value>),
}

impl<'a> TipUpdate<'a> {
    pub(crate) fn record(event: EventId, place: Option<&'a Arc<Value>>) -> Option<Self> {
        let place = place?;
        WorkTip::of(place)?;
        Some(Self::Record(event, place))
    }

    pub(crate) fn advance_same_branch(place: Option<&'a Arc<Value>>) -> Option<Self> {
        let place = place?;
        Some(Self::AdvanceSameBranch(Tip::of(place)?.branch, place))
    }

    fn replacement(self, current: Option<&PlacedTip>) -> Option<PlacedTip> {
        let (event, place) = match self {
            Self::Record(event, place) => (event, place),
            Self::AdvanceSameBranch(branch, place) => {
                let current = current?;
                if Tip::of(&current.place)?.branch != branch {
                    return None;
                }
                (current.event, place)
            }
        };
        Some(PlacedTip {
            event,
            place: Arc::clone(place),
        })
    }

    fn apply(self, target: &mut Option<PlacedTip>) {
        if let Some(tip) = self.replacement(target.as_ref()) {
            *target = Some(tip);
        }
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

    pub(crate) fn start_confirmed(&mut self, claim_id: EventId, tip: Option<PlacedTip>) {
        self.confirmed = tip;
        self.confirmed_claim = Some(claim_id);
        self.confirmed_endings.clear();
        self.released.clear();
    }

    pub(crate) fn update_confirmed(&mut self, update: TipUpdate<'_>) {
        update.apply(&mut self.confirmed);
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

    fn provisional_index(&self, claim_id: EventId) -> Result<usize, usize> {
        self.provisional
            .binary_search_by_key(&claim_id, |(id, _)| *id)
    }

    pub(crate) fn update_provisional(&mut self, claim_id: EventId, update: TipUpdate<'_>) {
        match self.provisional_index(claim_id) {
            Ok(at) => {
                if let Some((_, existing)) = self.provisional.get_mut(at)
                    && let Some(tip) = update.replacement(Some(existing))
                {
                    *existing = tip;
                }
            }
            Err(at) => {
                if let Some(tip) = update.replacement(None) {
                    self.provisional.insert(at, (claim_id, tip));
                }
            }
        }
    }

    pub(crate) fn take_provisional(&mut self, claim_id: EventId) -> Option<PlacedTip> {
        let at = self.provisional_index(claim_id).ok()?;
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

    pub(crate) fn update_released_if_owner(
        &mut self,
        who: &str,
        update: TipUpdate<'_>,
        mut seen: impl FnMut(EventId) -> bool,
    ) {
        for released in &mut self.released {
            if *released.owner == *who && seen(released.event) {
                update.apply(&mut released.tip);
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
        let at = self.provisional_index(claim_id).ok()?;
        self.provisional.get(at).map(|(_, tip)| tip.place.as_ref())
    }
}
