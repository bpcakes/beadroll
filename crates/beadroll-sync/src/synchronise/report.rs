use std::ffi::OsString;

use beadroll_core::json::{Fields, Value};
use beadroll_core::state::Rename;
use beadroll_store::{Sourced, Workspace};

use super::RenameBaseline;
use crate::error::Error;
use crate::link::MergeProgress;
use crate::tx::Kept;

#[derive(Clone, Debug, PartialEq)]
pub struct Synced {
    pub pulled: i64,
    pub pushed: i64,
    pub attempts: u32,
    pub tip: Option<String>,
    pub remote: OsString,
    pub ref_name: String,
    pub sync_repo_rebuilt: Option<String>,
    pub repacked: bool,
    pub issues: usize,
    pub renamed: Vec<Rename>,
    pub forked_journals: Vec<String>,
    pub confirmed: Vec<String>,
    pub waiting_events: usize,
    pub integrity: usize,
    pub cursor: String,
}

impl From<Synced> for Value {
    fn from(synced: Synced) -> Value {
        Fields::new()
            .with("pulled", synced.pulled)
            .with("pushed", synced.pushed)
            .with("attempts", i64::from(synced.attempts))
            .with("tip", synced.tip)
            .with("remote", synced.remote.to_string_lossy().into_owned())
            .with("ref", synced.ref_name)
            .with_some("sync_repo_rebuilt", synced.sync_repo_rebuilt)
            .with_some("repacked", synced.repacked.then_some(true))
            .with("issues", synced.issues as i64)
            .with("renamed", synced.renamed)
            .with("forked_journals", synced.forked_journals)
            .with("confirmed", synced.confirmed)
            .with("waiting_events", synced.waiting_events as i64)
            .with("integrity", synced.integrity as i64)
            .with("cursor", synced.cursor)
            .into_value()
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SyncFailureKind {
    #[default]
    BeforeMerge,
    AfterMerge,
    PushUncertain,
}

impl SyncFailureKind {
    pub(crate) fn merge(self, other: Self) -> Self {
        match (self, other) {
            (Self::PushUncertain, _) | (_, Self::PushUncertain) => Self::PushUncertain,
            (Self::AfterMerge, _) | (_, Self::AfterMerge) => Self::AfterMerge,
            (Self::BeforeMerge, Self::BeforeMerge) => Self::BeforeMerge,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SyncSideEffects {
    pub renamed: Vec<Rename>,
    pub forked_journals: Vec<String>,
    pub integrity: usize,
}

impl SyncSideEffects {
    pub fn is_empty(&self) -> bool {
        self.renamed.is_empty() && self.forked_journals.is_empty() && self.integrity == 0
    }
}

#[derive(Debug)]
pub struct SyncAttempt {
    pub outcome: Result<Synced, Error>,
    pub adopted: Option<Workspace>,
    pub failure_kind: SyncFailureKind,
    pub side_effects: SyncSideEffects,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExchangeOutcome {
    Synchronized,
    MergedPushFailed { warning: String },
    Unexchanged { warning: String },
    Skipped,
}

impl ExchangeOutcome {
    pub fn warning(&self) -> Option<&str> {
        match self {
            Self::MergedPushFailed { warning } | Self::Unexchanged { warning } => {
                Some(warning.as_str())
            }
            Self::Synchronized | Self::Skipped => None,
        }
    }

    pub fn into_warning(self) -> Option<String> {
        match self {
            Self::MergedPushFailed { warning } | Self::Unexchanged { warning } => Some(warning),
            Self::Synchronized | Self::Skipped => None,
        }
    }

    pub fn merged_remote(&self) -> bool {
        matches!(self, Self::Synchronized | Self::MergedPushFailed { .. })
    }
}

#[derive(Default)]
pub(super) struct ExchangeFacts {
    pub(super) forks: Vec<String>,
    last_state: Option<Box<Kept<Sourced>>>,
}

impl ExchangeFacts {
    pub(super) fn extend_forks(&mut self, forks: Vec<String>) {
        push_unique(&mut self.forks, forks);
    }

    pub(super) fn record_state_opt(&mut self, state: Option<Box<Kept<Sourced>>>) {
        if let Some(state) = state {
            self.last_state = Some(state);
        }
    }

    pub(super) fn keep_for_retry(
        &mut self,
        ws: &Workspace,
        baseline: &mut RenameBaseline,
        attempt: u32,
        rounds: u32,
        state: Option<Box<Kept<Sourced>>>,
    ) {
        if attempt < rounds {
            if baseline.is_captured() {
                baseline.unsettle();
                self.record_state_opt(state);
            } else {
                baseline.on_retry(ws, state.map(|kept| kept.into_value()));
            }
        } else {
            self.record_state_opt(state);
        }
    }

    pub(super) fn side_effects(
        &self,
        baseline: &RenameBaseline,
        progress: MergeProgress,
    ) -> SyncSideEffects {
        if progress != MergeProgress::Merged && self.forks.is_empty() {
            return SyncSideEffects::default();
        }
        let (renamed, integrity) = match self.last_state.as_deref() {
            Some(kept) => {
                let state = kept.state();
                (baseline.renamed(state), state.integrity().len())
            }
            None => (Vec::new(), 0),
        };
        SyncSideEffects {
            renamed,
            forked_journals: self.forks.clone(),
            integrity,
        }
    }
}

fn push_unique(dst: &mut Vec<String>, items: Vec<String>) {
    for item in items {
        if !dst.contains(&item) {
            dst.push(item);
        }
    }
}
