use std::collections::{HashMap, HashSet};

use beadroll_core::id::EventId;
use beadroll_core::state::{Claim, ClaimLocation, Issue, State, WorkTip};
use beadroll_store::{DefaultBranch, Holder, Label, OtherThreads};

const EXAMINED: usize = 50;

pub(super) struct LandedTip {
    pub(super) branch: Option<String>,
    pub(super) commit: String,
    pub(super) merge_commit: Option<String>,
}

pub(super) struct WorkCandidate<'s> {
    pub(super) issue: &'s Issue,
    pub(super) tip: WorkTip<'s>,
}

pub(super) fn issue_matches_branch(issue: &Issue, branch: &str) -> bool {
    if issue.claim().is_some() {
        return issue.confirmed_location().and_then(ClaimLocation::branch) == Some(branch);
    }
    if !issue.provisional_claims().is_empty() {
        return issue.provisional_claims().iter().any(|claim| {
            issue
                .provisional_location(claim.id)
                .and_then(ClaimLocation::branch)
                == Some(branch)
        });
    }
    if let Some(tip) = issue.released_work_tip() {
        return tip.branch == Some(branch);
    }
    issue.last_tip().is_some_and(|tip| tip.branch == branch)
}

pub(super) fn examined_candidates<'s>(
    st: &'s State,
    me: &Label,
    others: Option<&OtherThreads>,
) -> Vec<WorkCandidate<'s>> {
    let is_ours_confirmed = |claim: &Claim| {
        me.is(&claim.owner)
            || others.is_some_and(|others| others.thread_of(&Holder::from(claim)).is_some())
    };
    let mut found: Vec<WorkCandidate<'s>> = st
        .issues()
        .filter(|issue| !st.is_done(issue))
        .filter_map(|issue| {
            let tip = if let Some(claim) = issue.claim() {
                is_ours_confirmed(claim)
                    .then(|| issue.confirmed_work_tip_since_created())
                    .flatten()?
            } else if !issue.provisional_claims().is_empty() {
                issue.provisional_claims().iter().find_map(|claim| {
                    let ours = me.is(&claim.owner)
                        || others
                            .is_some_and(|others| others.thread_of(&Holder::from(claim)).is_some());
                    ours.then(|| issue.provisional_work_tip_since_created(claim.id))
                        .flatten()
                })?
            } else {
                issue.released_work_tip_since_created()?
            };
            Some(WorkCandidate { issue, tip })
        })
        .collect();
    found.sort_by(|a, b| {
        (b.issue.updated_at().cmp(a.issue.updated_at()))
            .then_with(|| a.issue.key().cmp(b.issue.key()))
    });
    found.truncate(EXAMINED);
    found
}

pub(super) fn detect_standing_landed<'s>(
    examined: &[WorkCandidate<'s>],
    peer_issues: &[&'s Issue],
    top_ready: &[&'s Issue],
    default: Option<&DefaultBranch>,
) -> HashMap<EventId, LandedTip> {
    let Some(default) = default else {
        return HashMap::new();
    };
    let mut seen = HashSet::new();
    let mut worked: Vec<(EventId, WorkTip<'s>)> = Vec::new();
    let mut push = |uid: EventId, tip: WorkTip<'s>| {
        if tip.branch != Some(default.name()) && seen.insert(uid) {
            worked.push((uid, tip));
        }
    };
    for candidate in examined {
        push(candidate.issue.uid(), candidate.tip);
    }
    for &issue in peer_issues {
        if let Some(tip) = issue.confirmed_work_tip_since_created() {
            push(issue.uid(), tip);
        }
    }
    for &issue in top_ready {
        if let Some(tip) = issue.released_work_tip_since_created() {
            push(issue.uid(), tip);
        }
    }
    if worked.is_empty() {
        return HashMap::new();
    }
    let commits: Vec<&str> = worked.iter().map(|(_, tip)| tip.commit).collect();
    let Ok(landed) = default.landed(&commits) else {
        return HashMap::new();
    };
    let mut out = HashMap::new();
    for ((uid, tip), entry) in worked.into_iter().zip(landed) {
        if let Some(entry) = entry {
            out.insert(
                uid,
                LandedTip {
                    branch: tip.branch.map(str::to_owned),
                    commit: tip.commit.to_owned(),
                    merge_commit: entry.merge_commit,
                },
            );
        }
    }
    out
}
