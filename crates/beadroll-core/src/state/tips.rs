mod work;

use std::sync::Arc;

use super::{Comment, HydratedIssue, Issue};
use crate::id::EventId;
use crate::json::Value;

pub(crate) use work::{IssueWork, PlacedTip, ReleasedWork};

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
        if let Some(tip) = self.work.confirmed.as_ref() {
            return Some(ClaimLocation::of_place(tip.place.as_ref()));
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
        self.work
            .confirmed
            .as_ref()
            .and_then(|tip| WorkTip::of(tip.place.as_ref()))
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
            [only] => only
                .tip
                .as_ref()
                .and_then(|tip| WorkTip::of(tip.place.as_ref())),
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
