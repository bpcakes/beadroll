use std::collections::HashMap;

use beadroll_core::id::EventId;
use beadroll_core::json::{Fields, Value};
use beadroll_core::state::{Issue, WorkTip};
use beadroll_store::{DefaultBranch, Settings};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LandedResolution {
    MembershipOnly,
    WithMergeCommit,
}

pub(crate) struct LandedReady {
    pub(crate) branch: Option<String>,
    pub(crate) commit: String,
    pub(crate) merge_commit: Option<String>,
    pub(crate) default_branch: String,
}

impl LandedReady {
    pub(crate) fn to_value(&self) -> Value {
        Fields::new()
            .with_some("branch", self.branch.as_deref())
            .with("commit", self.commit.as_str())
            .with_some("merge_commit", self.merge_commit.as_deref())
            .with("default_branch", self.default_branch.as_str())
            .into_value()
    }
}

#[derive(Default)]
pub(crate) struct LandedReadySet {
    default_branch: Option<String>,
    entries: HashMap<EventId, LandedReady>,
}

impl LandedReadySet {
    pub(crate) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    pub(crate) fn contains(&self, uid: EventId) -> bool {
        self.entries.contains_key(&uid)
    }

    pub(crate) fn get(&self, uid: EventId) -> Option<&LandedReady> {
        self.entries.get(&uid)
    }

    pub(crate) fn default_branch(&self) -> &str {
        self.default_branch
            .as_deref()
            .unwrap_or("the default branch")
    }
}

pub(crate) fn detect_landed_ready(
    settings: &Settings,
    items: &[&Issue],
    resolution: LandedResolution,
) -> LandedReadySet {
    let candidates: Vec<(&Issue, WorkTip<'_>)> = items
        .iter()
        .copied()
        .filter_map(|issue| Some((issue, issue.released_work_tip_since_created()?)))
        .collect();
    if candidates.is_empty() {
        return LandedReadySet::default();
    }
    let Ok(Some(default)) = DefaultBranch::find(settings) else {
        return LandedReadySet::default();
    };
    let worked: Vec<(&Issue, WorkTip<'_>)> = candidates
        .into_iter()
        .filter(|(_, tip)| tip.branch != Some(default.name()))
        .collect();
    if worked.is_empty() {
        return LandedReadySet::default();
    }
    let commits: Vec<&str> = worked.iter().map(|(_, tip)| tip.commit).collect();
    let mut entries = HashMap::new();
    match resolution {
        LandedResolution::MembershipOnly => {
            let Ok(merged) = default.merged(&commits) else {
                return LandedReadySet::default();
            };
            for ((issue, tip), is_merged) in worked.into_iter().zip(merged) {
                if is_merged {
                    entries.insert(
                        issue.uid(),
                        LandedReady {
                            branch: tip.branch.map(str::to_owned),
                            commit: tip.commit.to_owned(),
                            merge_commit: None,
                            default_branch: default.name().to_owned(),
                        },
                    );
                }
            }
        }
        LandedResolution::WithMergeCommit => {
            let Ok(landed) = default.landed(&commits) else {
                return LandedReadySet::default();
            };
            for ((issue, tip), entry) in worked.into_iter().zip(landed) {
                if let Some(entry) = entry {
                    entries.insert(
                        issue.uid(),
                        LandedReady {
                            branch: tip.branch.map(str::to_owned),
                            commit: tip.commit.to_owned(),
                            merge_commit: entry.merge_commit,
                            default_branch: default.name().to_owned(),
                        },
                    );
                }
            }
        }
    }
    LandedReadySet {
        default_branch: (!entries.is_empty()).then(|| default.name().to_owned()),
        entries,
    }
}
