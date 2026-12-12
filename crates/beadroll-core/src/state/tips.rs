use std::sync::Arc;

use super::{Comment, HydratedIssue, Issue};
use crate::json::Value;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Tip<'a> {
    pub branch: &'a str,
    pub commit: &'a str,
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

impl Issue {
    pub fn last_tip(&self) -> Option<Tip<'_>> {
        self.where_().and_then(Tip::of)
    }

    pub fn tip_since_created(&self) -> Option<Tip<'_>> {
        let last = self.last_tip()?;
        let created = self.origin.place.as_deref().and_then(Tip::of);
        (created != Some(last)).then_some(last)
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
