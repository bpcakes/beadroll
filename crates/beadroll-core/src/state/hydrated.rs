use std::ops::Deref;

use crate::event::Field;
use crate::id::EventId;
use crate::json::{Object, Value};

use super::{
    Comment, DepTags, EndedClaim, HydratedState, Issue, LostClaim, MissingTexts, Registers,
    ReleasedOffline, ReopenNote, Stale, is_text,
};

/// ```compile_fail,E0624
/// use beadroll_core::state::Issue;
/// fn comments(issue: &Issue) { issue.comments(); }
/// ```
/// ```compile_fail,E0308
/// use beadroll_core::state::{Issue, State};
/// fn detail(state: &State, issue: &Issue) { state.detail(issue); }
/// ```
/// ```compile_fail,E0599
/// use beadroll_core::state::{Issue, Target};
/// fn lookup(issue: &Issue, to: &Target) {
///     if let Some(meta) = issue.deps().get(to, "blocks") { meta.members(); }
/// }
/// ```
/// ```compile_fail,E0599
/// use beadroll_core::state::Issue;
/// fn metadata(issue: &Issue) { for (_, meta) in issue.deps().iter() { meta.members(); } }
/// ```
/// ```compile_fail,E0277
/// use beadroll_core::state::Issue;
/// fn metadata(issue: &Issue) { for (_, meta) in issue.deps() { meta.members(); } }
/// ```
/// ```compile_fail,E0599
/// use beadroll_core::state::Issue;
/// fn tags(issue: &Issue) { issue.dep_tags(); }
/// ```
#[derive(Clone, Copy, Debug)]
pub struct HydratedIssue<'a>(&'a Issue);

impl<'a> HydratedIssue<'a> {
    pub fn as_issue(self) -> &'a Issue {
        self.0
    }

    pub fn field(self, field: Field) -> Option<&'a Value> {
        self.0.field(field)
    }

    pub fn get(self, field: Field) -> Option<&'a Value> {
        self.0.get(field)
    }

    pub fn registers(self) -> &'a Registers {
        self.0.registers()
    }

    pub fn dep_tags(self) -> &'a DepTags {
        self.0.dependency_tags()
    }

    pub fn comments(self) -> &'a [Comment] {
        self.0.comments()
    }

    pub fn extra(self) -> &'a Object {
        self.0.extra()
    }

    pub fn claim_history(self) -> &'a [EndedClaim] {
        self.0.claim_history()
    }

    pub fn released_offline(self) -> &'a [ReleasedOffline] {
        self.0.released_offline()
    }

    pub fn reopen_reason(self) -> Option<&'a ReopenNote> {
        self.0.reopen_reason()
    }

    pub fn lost_claims(self) -> &'a [LostClaim] {
        self.0.lost_claims()
    }

    pub fn stale(self) -> &'a [Stale] {
        self.0.stale()
    }

    pub fn is_stale(self, event: EventId) -> bool {
        self.0.stale().iter().any(|stale| stale.event == event)
    }
}

impl Deref for HydratedIssue<'_> {
    type Target = Issue;

    fn deref(&self) -> &Issue {
        self.0
    }
}

impl HydratedState<'_> {
    pub(crate) fn hydrated_issues_by_key(&self) -> impl Iterator<Item = HydratedIssue<'_>> {
        self.issues_by_key().into_iter().map(HydratedIssue)
    }
}

impl Issue {
    pub fn hydrated(&self) -> Result<HydratedIssue<'_>, MissingTexts> {
        if self.texts().here() {
            Ok(HydratedIssue(self))
        } else {
            Err(MissingTexts { issue: self.uid() })
        }
    }

    pub fn read_field(&self, field: Field) -> Result<Option<&Value>, MissingTexts> {
        if is_text(field) {
            self.hydrated()?;
        }
        Ok(self.field(field))
    }
}
