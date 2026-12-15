use std::sync::Arc;

use super::{Comment, HydratedIssue, Issue, Knowledge};
use crate::id::EventId;
use crate::json::Value;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Tip<'a> {
    pub branch: &'a str,
    pub commit: &'a str,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WorkTip<'a> {
    pub branch: Option<&'a str>,
    pub commit: &'a str,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClaimLocation<'a> {
    Branched {
        branch: &'a str,
        commit: Option<&'a str>,
    },
    Detached {
        commit: &'a str,
    },
    Unplaced,
}

impl<'a> ClaimLocation<'a> {
    pub fn of_place(place: &'a Value) -> Self {
        let text = |key: &str| {
            place
                .get(key)
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty())
        };
        match (text("branch"), text("commit")) {
            (Some(branch), commit) => ClaimLocation::Branched { branch, commit },
            (None, Some(commit)) => ClaimLocation::Detached { commit },
            (None, None) => ClaimLocation::Unplaced,
        }
    }

    pub fn branch(self) -> Option<&'a str> {
        match self {
            ClaimLocation::Branched { branch, .. } => Some(branch),
            ClaimLocation::Detached { .. } | ClaimLocation::Unplaced => None,
        }
    }

    pub fn commit(self) -> Option<&'a str> {
        match self {
            ClaimLocation::Branched { commit, .. } => commit,
            ClaimLocation::Detached { commit } => Some(commit),
            ClaimLocation::Unplaced => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ReleasedWork {
    pub(crate) event: EventId,
    pub(crate) owner: Arc<str>,
    pub(crate) tip: Option<Arc<Value>>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct IssueWork {
    pub(crate) confirmed: Option<Arc<Value>>,
    pub(crate) provisional: Vec<(EventId, Arc<Value>)>,
    pub(crate) confirmed_epoch: Option<EventId>,
    pub(crate) released: Vec<ReleasedWork>,
}

fn valid_work_tip(place: Option<&Arc<Value>>) -> Option<Arc<Value>> {
    place
        .filter(|place| WorkTip::of(place).is_some())
        .map(Arc::clone)
}

fn advance_if_same_branch(slot: &mut Option<Arc<Value>>, place: Option<&Arc<Value>>) {
    let Some(current) = slot
        .as_deref()
        .and_then(WorkTip::of)
        .and_then(|tip| tip.branch)
    else {
        return;
    };
    let Some(place) = valid_work_tip(place) else {
        return;
    };
    if WorkTip::of(&place).and_then(|tip| tip.branch) == Some(current) {
        *slot = Some(place);
    }
}

impl IssueWork {
    pub(crate) fn start_confirmed(&mut self, claim_id: EventId, place: Option<&Arc<Value>>) {
        self.confirmed = valid_work_tip(place);
        self.confirmed_epoch = Some(claim_id);
        self.released.clear();
    }

    pub(crate) fn record_confirmed(&mut self, place: Option<&Arc<Value>>) {
        if let Some(tip) = valid_work_tip(place) {
            self.confirmed = Some(tip);
        }
    }

    pub(crate) fn advance_confirmed_same_branch(&mut self, place: Option<&Arc<Value>>) {
        advance_if_same_branch(&mut self.confirmed, place);
    }

    pub(crate) fn take_confirmed(&mut self) -> Option<Arc<Value>> {
        self.confirmed.take()
    }

    pub(crate) fn clear_confirmed(&mut self) {
        self.confirmed = None;
    }

    pub(crate) fn record_provisional(&mut self, claim_id: EventId, place: Option<&Arc<Value>>) {
        let Some(tip) = valid_work_tip(place) else {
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
        let Some((_, existing)) = self.provisional.get_mut(at) else {
            return;
        };
        let mut slot = Some(Arc::clone(existing));
        advance_if_same_branch(&mut slot, place);
        if let Some(updated) = slot {
            *existing = updated;
        }
    }

    pub(crate) fn take_provisional(&mut self, claim_id: EventId) -> Option<Arc<Value>> {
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
        owner: Arc<str>,
        tip: Option<Arc<Value>>,
    ) {
        self.confirmed_epoch = Some(release_id);
        self.released.clear();
        self.released.push(ReleasedWork {
            event: release_id,
            owner,
            tip,
        });
    }

    pub(crate) fn release_provisional(
        &mut self,
        release_id: EventId,
        claim_ids: &[EventId],
        owner: Arc<str>,
        tip: Option<Arc<Value>>,
        k: &Knowledge,
    ) {
        if let Some(epoch) = self.confirmed_epoch
            && !claim_ids.iter().any(|id| k.saw(*id, epoch))
        {
            return;
        }
        self.released
            .retain(|old| !claim_ids.iter().any(|id| k.saw(*id, old.event)));
        let entry = ReleasedWork {
            event: release_id,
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
        who: &str,
        place: Option<&Arc<Value>>,
        mut seen: impl FnMut(EventId) -> bool,
    ) {
        let Some(tip) = valid_work_tip(place) else {
            return;
        };
        for released in &mut self.released {
            if *released.owner == *who && seen(released.event) {
                released.tip = Some(Arc::clone(&tip));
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
            if *released.owner == *who && seen(released.event) {
                advance_if_same_branch(&mut released.tip, place);
            }
        }
    }

    pub(crate) fn clear_released_seen(&mut self, mut seen: impl FnMut(EventId) -> bool) {
        self.released.retain(|released| !seen(released.event));
        if self.confirmed_epoch.is_some_and(&mut seen) {
            self.confirmed_epoch = None;
        }
    }

    pub(crate) fn provisional_place(&self, claim_id: EventId) -> Option<&Value> {
        let at = self
            .provisional
            .binary_search_by_key(&claim_id, |(id, _)| *id)
            .ok()?;
        self.provisional.get(at).map(|(_, tip)| tip.as_ref())
    }
}

impl<'a> Tip<'a> {
    pub fn of(place: &'a Value) -> Option<Tip<'a>> {
        let text = |key: &str| {
            let member = place.get(key).and_then(Value::as_str);
            member.filter(|text| !text.is_empty())
        };
        Some(Tip {
            branch: text("branch")?,
            commit: text("commit")?,
        })
    }
}

impl<'a> WorkTip<'a> {
    pub fn of(place: &'a Value) -> Option<WorkTip<'a>> {
        let text = |key: &str| {
            let member = place.get(key).and_then(Value::as_str);
            member.filter(|text| !text.is_empty())
        };
        Some(WorkTip {
            branch: text("branch"),
            commit: text("commit")?,
        })
    }
}

impl Issue {
    pub fn last_tip(&self) -> Option<Tip<'_>> {
        self.where_().and_then(Tip::of)
    }

    pub fn tip_since_created(&self) -> Option<Tip<'_>> {
        let last = self.last_tip()?;
        let created = self.origin.place.as_deref().and_then(Tip::of);
        (created != Some(last)).then_some(last)
    }

    fn since_created<'a>(&'a self, tip: Option<WorkTip<'a>>) -> Option<WorkTip<'a>> {
        let tip = tip?;
        let created = self.origin.place.as_deref().and_then(WorkTip::of);
        (created != Some(tip)).then_some(tip)
    }

    pub fn confirmed_location(&self) -> Option<ClaimLocation<'_>> {
        let held = self.claim.as_deref()?;
        if let Some(place) = self.work.confirmed.as_deref() {
            return Some(ClaimLocation::of_place(place));
        }
        Some(
            held.where_
                .as_deref()
                .filter(|place| place.truthy())
                .map_or(ClaimLocation::Unplaced, ClaimLocation::of_place),
        )
    }

    pub fn confirmed_work_tip(&self) -> Option<WorkTip<'_>> {
        self.claim.as_deref()?;
        self.work.confirmed.as_deref().and_then(WorkTip::of)
    }

    pub fn confirmed_work_tip_since_created(&self) -> Option<WorkTip<'_>> {
        self.since_created(self.confirmed_work_tip())
    }

    pub fn provisional_work_tip(&self, claim_id: EventId) -> Option<WorkTip<'_>> {
        self.work.provisional_place(claim_id).and_then(WorkTip::of)
    }

    pub fn provisional_work_tip_since_created(&self, claim_id: EventId) -> Option<WorkTip<'_>> {
        self.since_created(self.provisional_work_tip(claim_id))
    }

    pub fn provisional_location(&self, claim_id: EventId) -> Option<ClaimLocation<'_>> {
        let _claim = self
            .provisional_claims
            .iter()
            .find(|claim| claim.id == claim_id)?;
        Some(
            self.work
                .provisional_place(claim_id)
                .map_or(ClaimLocation::Unplaced, ClaimLocation::of_place),
        )
    }

    pub fn released_work_tip(&self) -> Option<WorkTip<'_>> {
        match self.work.released.as_slice() {
            [only] => only.tip.as_deref().and_then(WorkTip::of),
            _ => None,
        }
    }

    pub fn released_work_tip_since_created(&self) -> Option<WorkTip<'_>> {
        self.since_created(self.released_work_tip())
    }

    pub fn holder_work_tip(&self) -> Option<WorkTip<'_>> {
        if self.claim.is_some() {
            return self.confirmed_work_tip();
        }
        if !self.provisional_claims.is_empty() {
            return self
                .provisional_claims
                .iter()
                .rev()
                .find_map(|claim| self.provisional_work_tip(claim.id));
        }
        self.released_work_tip()
    }

    pub fn holder_work_tip_since_created(&self) -> Option<WorkTip<'_>> {
        self.since_created(self.holder_work_tip())
    }
}

impl HydratedIssue<'_> {
    pub fn held_on_last_branch(self) -> bool {
        let issue = self.as_issue();
        let Some(last) = issue.last_tip() else {
            return false;
        };
        let there = |place: &Option<Arc<Value>>| {
            (place.as_deref().and_then(Tip::of)).is_some_and(|tip| tip.branch == last.branch)
        };
        let ended = issue.claim_history.iter().map(|ended| &ended.claim);
        let confirmed = (ended.chain(issue.claim.as_deref())).map(|c| (&c.owner, &c.where_));
        let offline = (issue.provisional_claims.iter())
            .chain(
                issue
                    .released_offline
                    .iter()
                    .map(|released| &released.claim),
            )
            .map(|c| (&c.owner, &c.where_));
        let claims: Vec<(&Arc<str>, &Option<Arc<Value>>)> = confirmed.chain(offline).collect();
        if claims.iter().any(|(_, place)| there(place)) {
            return true;
        }
        issue.comments.iter().any(|comment| match comment {
            Comment::Native { where_, .. } => {
                let writer = comment.writer();
                there(where_) && claims.iter().any(|(owner, _)| Some(*owner) == writer)
            }
            Comment::Imported(_) => false,
        })
    }
}
