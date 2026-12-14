use std::sync::Arc;

use super::{Comment, HydratedIssue, Issue};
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

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct HolderWork {
    pub(crate) tip: Option<Arc<Value>>,
    pub(crate) holders: Vec<Arc<str>>,
}

impl HolderWork {
    pub(crate) fn is_holder(&self, who: &str) -> bool {
        self.holders.iter().any(|holder| **holder == *who)
    }

    pub(crate) fn add_holder(&mut self, who: Arc<str>) {
        if !self.is_holder(&who) {
            self.holders.push(who);
        }
    }

    pub(crate) fn set_holders(&mut self, who: Arc<str>, others: impl Iterator<Item = Arc<str>>) {
        self.holders.clear();
        self.holders.push(who);
        for other in others {
            self.add_holder(other);
        }
    }

    pub(crate) fn record_tip(&mut self, place: Option<&Arc<Value>>) {
        if let Some(place) = place.filter(|place| WorkTip::of(place).is_some()) {
            self.tip = Some(Arc::clone(place));
        }
    }

    pub(crate) fn advance_same_branch(&mut self, place: Option<&Arc<Value>>) {
        let Some(current) = self
            .tip
            .as_deref()
            .and_then(WorkTip::of)
            .and_then(|tip| tip.branch)
        else {
            return;
        };
        let Some(place) = place else {
            return;
        };
        if WorkTip::of(place).and_then(|tip| tip.branch) == Some(current) {
            self.tip = Some(Arc::clone(place));
        }
    }

    pub(crate) fn clear(&mut self) {
        self.tip = None;
        self.holders.clear();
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

    pub fn holder_work_tip(&self) -> Option<WorkTip<'_>> {
        self.holder_work.tip.as_deref().and_then(WorkTip::of)
    }

    pub fn holder_work_tip_since_created(&self) -> Option<WorkTip<'_>> {
        let last = self.holder_work_tip()?;
        let created = self.origin.place.as_deref().and_then(WorkTip::of);
        (created != Some(last)).then_some(last)
    }

    pub fn holder_work_branch(&self) -> Option<&str> {
        self.holder_work_tip().and_then(|tip| tip.branch)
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
