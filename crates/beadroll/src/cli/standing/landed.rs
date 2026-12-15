use std::collections::{HashMap, HashSet};

use beadroll_core::id::EventId;
use beadroll_core::state::{Claim, ClaimLocation, Issue, State, WorkTip};
use beadroll_store::{DefaultBranch, Holder, Label, LandedCommit, OtherThreads};

const EXAMINED: usize = 50;

#[derive(Clone, Debug)]
pub(super) struct LandedTip {
    pub(super) branch: Option<String>,
    pub(super) commit: String,
    pub(super) merge_commit: Option<String>,
}

pub(super) struct ExaminedTip<'s> {
    pub(super) claim_id: Option<EventId>,
    pub(super) tip: WorkTip<'s>,
}

pub(super) struct ExaminedIssue<'s> {
    pub(super) issue: &'s Issue,
    pub(super) tips: Vec<ExaminedTip<'s>>,
}

pub(super) struct MergedEntry<'s> {
    pub(super) issue: &'s Issue,
    pub(super) claim_id: Option<EventId>,
    pub(super) tip: LandedTip,
}

#[derive(Default)]
pub(super) struct LandedIndex {
    default_branch: Option<String>,
    commits: HashMap<String, LandedCommit>,
}

impl LandedIndex {
    pub(super) fn of(&self, tip: WorkTip<'_>) -> Option<LandedTip> {
        if tip.branch.is_some() && tip.branch == self.default_branch.as_deref() {
            return None;
        }
        let entry = self.commits.get(tip.commit)?;
        Some(LandedTip {
            branch: tip.branch.map(str::to_owned),
            commit: tip.commit.to_owned(),
            merge_commit: entry.merge_commit.clone(),
        })
    }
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
) -> Vec<ExaminedIssue<'s>> {
    let is_ours_confirmed = |claim: &Claim| {
        me.is(&claim.owner)
            || others.is_some_and(|others| others.thread_of(&Holder::from(claim)).is_some())
    };
    let mut found: Vec<ExaminedIssue<'s>> = st
        .issues()
        .filter(|issue| !st.is_done(issue))
        .filter_map(|issue| {
            let tips = if let Some(claim) = issue.claim() {
                let tip = is_ours_confirmed(claim)
                    .then(|| issue.confirmed_work_tip_since_created())
                    .flatten()?;
                vec![ExaminedTip {
                    claim_id: Some(claim.id),
                    tip,
                }]
            } else if !issue.provisional_claims().is_empty() {
                let tips: Vec<ExaminedTip<'s>> = issue
                    .provisional_claims()
                    .iter()
                    .filter_map(|claim| {
                        let ours = me.is(&claim.owner)
                            || others.is_some_and(|others| {
                                others.thread_of(&Holder::from(claim)).is_some()
                            });
                        let tip = ours
                            .then(|| issue.provisional_work_tip_since_created(claim.id))
                            .flatten()?;
                        Some(ExaminedTip {
                            claim_id: Some(claim.id),
                            tip,
                        })
                    })
                    .collect();
                if tips.is_empty() {
                    return None;
                }
                tips
            } else {
                let tip = issue.released_work_tip_since_created()?;
                vec![ExaminedTip {
                    claim_id: None,
                    tip,
                }]
            };
            Some(ExaminedIssue { issue, tips })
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
    examined: &[ExaminedIssue<'s>],
    elsewhere_tips: &[WorkTip<'s>],
    peer_issues: &[&'s Issue],
    top_ready: &[&'s Issue],
    default: Option<&DefaultBranch>,
) -> LandedIndex {
    let Some(default) = default else {
        return LandedIndex::default();
    };
    let mut seen = HashSet::new();
    let mut commits: Vec<&'s str> = Vec::new();
    let mut push = |tip: WorkTip<'s>| {
        if tip.branch != Some(default.name()) && seen.insert(tip.commit) {
            commits.push(tip.commit);
        }
    };
    for candidate in examined {
        for entry in &candidate.tips {
            push(entry.tip);
        }
    }
    for &tip in elsewhere_tips {
        push(tip);
    }
    for &issue in peer_issues {
        if let Some(tip) = issue.confirmed_work_tip_since_created() {
            push(tip);
        }
    }
    for &issue in top_ready {
        if let Some(tip) = issue.released_work_tip_since_created() {
            push(tip);
        }
    }
    if commits.is_empty() {
        return LandedIndex::default();
    }
    let Ok(landed) = default.landed(&commits) else {
        return LandedIndex::default();
    };
    let mut resolved = HashMap::new();
    for (commit, entry) in commits.into_iter().zip(landed) {
        if let Some(entry) = entry {
            resolved.insert(commit.to_owned(), entry);
        }
    }
    LandedIndex {
        default_branch: Some(default.name().to_owned()),
        commits: resolved,
    }
}

pub(super) fn select_merged_entries<'s>(
    examined: &[ExaminedIssue<'s>],
    preferred_claim: impl Fn(EventId) -> Option<EventId>,
    landed: &LandedIndex,
) -> Vec<MergedEntry<'s>> {
    examined
        .iter()
        .filter_map(|candidate| {
            if let Some(claim_id) = preferred_claim(candidate.issue.uid())
                && let Some(tip) = candidate
                    .tips
                    .iter()
                    .find(|entry| entry.claim_id == Some(claim_id))
                    .and_then(|entry| landed.of(entry.tip))
            {
                return Some(MergedEntry {
                    issue: candidate.issue,
                    claim_id: Some(claim_id),
                    tip,
                });
            }
            candidate.tips.iter().find_map(|entry| {
                Some(MergedEntry {
                    issue: candidate.issue,
                    claim_id: entry.claim_id,
                    tip: landed.of(entry.tip)?,
                })
            })
        })
        .collect()
}
