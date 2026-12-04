//! The branch tips an issue's events recorded: what tells a branch that moved while the issue was
//! worked on from one only ever seen at the commit it started from.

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
    /// issue nothing touched since it was made, or touched only where it was made, has none. Read
    /// without its texts, so that a reader asks for the texts of these issues alone before it asks
    /// [`HydratedIssue::branch_moved`].
    pub fn tip_since_created(&self) -> Option<Tip<'_>> {
        let last = self.last_tip()?;
        let created = self.origin.place.as_deref().and_then(Tip::of);
        (created != Some(last)).then_some(last)
    }
}

impl<'a> HydratedIssue<'a> {
    /// The tips its events recorded, as far as it keeps them: where it was created, where each of
    /// its claims was made (those that ended, the current one and the offline ones), where each
    /// comment made here was written, and where it was last worked on. Of the other events (a
    /// `set`, a label, a dependency) it keeps only the last one's place.
    pub fn tips(self) -> Vec<Tip<'a>> {
        let issue = self.as_issue();
        let ended = issue.claim_history.iter().map(|ended| &ended.claim.where_);
        let offline = issue.provisional_claims.iter().map(|claim| &claim.where_);
        let comments = issue.comments.iter().filter_map(|comment| match comment {
            Comment::Native { where_, .. } => Some(where_),
            Comment::Imported(_) => None,
        });
        std::iter::once(&issue.origin.place)
            .chain(ended)
            .chain(issue.claim.as_deref().map(|claim| &claim.where_))
            .chain(offline)
            .chain(comments)
            .chain(std::iter::once(&issue.where_))
            .filter_map(|place| place.as_deref().and_then(Tip::of))
            .collect()
    }

    /// Whether its events recorded the branch it was last worked on at more than one commit: the
    /// branch moved while the issue was worked on, by a commit made on it or by following another
    /// branch. A branch created for the issue and not committed to since is recorded at one commit
    /// however many events were made on it, and so is one whose every earlier event was made
    /// elsewhere.
    pub fn branch_moved(self) -> bool {
        let Some(last) = self.as_issue().last_tip() else {
            return false;
        };
        self.tips()
            .iter()
            .any(|tip| tip.branch == last.branch && tip.commit != last.commit)
    }
}
