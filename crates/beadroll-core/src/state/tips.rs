//! The branch tip an issue was last worked on, and whether someone who held the issue was on that
//! branch: what tells work on an issue from an event anyone made on it while working on something
//! else.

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
    /// [`HydratedIssue::held_on_last_branch`].
    pub fn tip_since_created(&self) -> Option<Tip<'_>> {
        let last = self.last_tip()?;
        let created = self.origin.place.as_deref().and_then(Tip::of);
        (created != Some(last)).then_some(last)
    }
}

impl HydratedIssue<'_> {
    /// Whether someone who held it was on the branch of its last tip, at that commit or another:
    /// a claim on it was made on that branch (one that ended, the current one, an offline one or
    /// an offline one released), or someone who made such a claim wrote a comment there, whatever
    /// author the comment states. A holder there at another commit means the branch moved while
    /// the issue was worked on: claimed where the branch began, committed to, then released or set
    /// from the new commit. The last tip alone is where anyone last touched the issue: a comment,
    /// a label or a priority given from a branch that works on something else records that branch
    /// too, at however many commits, and says nothing of where the issue's own work is.
    ///
    /// Of a release, a `set` or a dependency the issue keeps the place only when it is its last
    /// event, without who made it, so a holder who did nothing else on the branch is not seen.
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
            .chain(&issue.released_offline)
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
