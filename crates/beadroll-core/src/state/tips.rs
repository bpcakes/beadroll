//! The branch tip an issue was last worked on, and whether someone who held the issue was there:
//! what tells work on an issue from an event anyone made on it while working on something else.

use std::sync::Arc;

use super::{Comment, HydratedIssue, Issue};
use crate::json::Value;

/// A branch and the commit it was at when an event was made: an event's `where`, when it names
/// both.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Tip<'a> {
    /// The branch's name, as the event recorded it.
    pub branch: &'a str,
    /// The commit it was at, as the event recorded it.
    pub commit: &'a str,
}

impl<'a> Tip<'a> {
    /// The tip `place` records: `None` when it names no branch (a detached HEAD) or no commit, or
    /// either as something other than text.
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
    /// The tip it was last worked on ([`Issue::where_`]), when that names a branch and a commit.
    pub fn last_tip(&self) -> Option<Tip<'_>> {
        self.where_().and_then(Tip::of)
    }

    /// Its last tip, when an event after its create recorded another place than the create did: an
    /// issue nothing touched since it was made, or touched only where it was made, as one filed
    /// from a branch that works on something else, has none. Read without its texts, so that a
    /// reader asks for the texts of these issues alone before it asks
    /// [`HydratedIssue::held_at_last_tip`].
    pub fn tip_since_created(&self) -> Option<Tip<'_>> {
        let last = self.last_tip()?;
        let created = self.origin.place.as_deref().and_then(Tip::of);
        (created != Some(last)).then_some(last)
    }
}

impl HydratedIssue<'_> {
    /// Whether someone who held it was at its last tip: a claim on it was made there (one that
    /// ended, the current one or an offline one), or someone who made such a claim commented
    /// there. The last tip alone is where anyone last touched the issue: a comment, a label or a
    /// priority given from a branch that works on something else records that branch too, and
    /// says nothing of where the issue's own work is.
    ///
    /// Of a release, a `set` or a dependency the issue keeps the place only when it is its last
    /// event, without who made it, so a holder who did nothing else there is not seen.
    pub fn held_at_last_tip(self) -> bool {
        let issue = self.as_issue();
        let Some(last) = issue.last_tip() else {
            return false;
        };
        let there = |place: &Option<Arc<Value>>| place.as_deref().and_then(Tip::of) == Some(last);
        let ended = issue.claim_history.iter().map(|ended| &ended.claim);
        let confirmed = (ended.chain(issue.claim.as_deref())).map(|c| (&c.owner, &c.where_));
        let offline = (issue.provisional_claims.iter()).map(|c| (&c.owner, &c.where_));
        let claims: Vec<(&Arc<str>, &Option<Arc<Value>>)> = confirmed.chain(offline).collect();
        if claims.iter().any(|(_, place)| there(place)) {
            return true;
        }
        issue.comments.iter().any(|comment| match comment {
            Comment::Native { author, where_, .. } => {
                there(where_) && claims.iter().any(|(owner, _)| *owner == author)
            }
            Comment::Imported(_) => false,
        })
    }
}
