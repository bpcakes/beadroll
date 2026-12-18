use beadroll_core::id::EventId;
use beadroll_core::state::{ClaimLocation, Issue, State, WorkTip};
use beadroll_store::{Holder, OtherThreads};

use super::landed::LandedTip;
use super::render::{ElsewhereClaim, span};
use crate::cli::output::visible;
use crate::commands::ClaimActivity;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ElsewhereKind {
    Confirmed,
    Provisional,
}

impl ElsewhereKind {
    fn as_str(self) -> &'static str {
        match self {
            ElsewhereKind::Confirmed => "confirmed",
            ElsewhereKind::Provisional => "provisional",
        }
    }
}

pub(super) struct Elsewhere<'s> {
    pub(super) issue: &'s Issue,
    pub(super) claim_id: EventId,
    pub(super) owner: &'s str,
    pub(super) kind: ElsewhereKind,
    pub(super) activity: ClaimActivity,
    pub(super) landed: Option<LandedTip>,
}

pub(super) fn held_elsewhere<'s>(st: &'s State, others: &OtherThreads) -> Vec<Elsewhere<'s>> {
    let mut found = Vec::new();
    for issue in st.issues().filter(|issue| !st.is_done(issue)) {
        let elsewhere = |holder: Holder<'s>, claim_id, kind| {
            let thread = others.thread_of(&holder)?;
            let activity = ClaimActivity::for_thread(
                st,
                holder.machine,
                holder.agent,
                (!thread.is_empty()).then_some(thread),
                claim_id,
            );
            Some(Elsewhere {
                issue,
                claim_id,
                owner: holder.owner,
                kind,
                activity,
                landed: None,
            })
        };
        let other = match issue.claim() {
            Some(claim) => elsewhere(claim.into(), claim.id, ElsewhereKind::Confirmed),
            None => issue
                .provisional_claims()
                .iter()
                .find_map(|claim| elsewhere(claim.into(), claim.id, ElsewhereKind::Provisional)),
        };
        if let Some(other) = other {
            found.push(other);
        }
    }
    found.sort_by(|a, b| {
        (b.activity.millis().cmp(&a.activity.millis()))
            .then_with(|| a.issue.key().cmp(b.issue.key()))
    });
    found
}

impl<'s> Elsewhere<'s> {
    fn branch(&self) -> Option<&'s str> {
        match self.kind {
            ElsewhereKind::Confirmed => self
                .issue
                .confirmed_location()
                .and_then(ClaimLocation::branch),
            ElsewhereKind::Provisional => self
                .issue
                .provisional_location(self.claim_id)
                .and_then(ClaimLocation::branch),
        }
    }

    pub(super) fn work_tip_since_created(&self) -> Option<WorkTip<'s>> {
        match self.kind {
            ElsewhereKind::Confirmed => self.issue.confirmed_work_tip_since_created(),
            ElsewhereKind::Provisional => {
                self.issue.provisional_work_tip_since_created(self.claim_id)
            }
        }
    }

    pub(super) fn is_merged(&self) -> bool {
        self.landed.is_some()
    }

    pub(super) fn named(&self, now: f64) -> String {
        let mut parts = Vec::new();
        if self.kind == ElsewhereKind::Provisional {
            parts.push("provisional".to_owned());
        }
        if let Some(branch) = self.branch() {
            parts.push(visible(branch));
        }
        if self.is_merged() {
            parts.push("merged".to_owned());
        }
        parts.push(format!("idle {}", span(self.activity.idle_minutes(now))));
        format!("{} ({})", self.issue.key(), parts.join(", "))
    }

    pub(super) fn to_claim(&self, now: f64) -> ElsewhereClaim {
        ElsewhereClaim {
            id: self.issue.key().to_owned(),
            owner: self.owner.to_owned(),
            state: self.kind.as_str(),
            branch: self.branch().map(str::to_owned),
            activity: self.activity.view(now),
            merged: self.is_merged(),
            merge_commit: self
                .landed
                .as_ref()
                .and_then(|entry| entry.merge_commit.clone()),
        }
    }
}
