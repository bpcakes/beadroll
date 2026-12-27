use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use beadroll_core::id::EventId;
use beadroll_store::{Sourced, Workspace};

use crate::error::Error;
use crate::tx::{DeferredGuard, DeferredOwned};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MergeProgress {
    #[default]
    Untouched,
    Merged,
}

impl MergeProgress {
    pub(crate) fn merge(self, other: Self) -> Self {
        match (self, other) {
            (Self::Untouched, Self::Untouched) => Self::Untouched,
            _ => Self::Merged,
        }
    }
}

pub(crate) struct Merged<'d> {
    pub state: DeferredGuard<'d, Sourced>,
    pub pulled: i64,
    pub progress: MergeProgress,
    pub facts: DeferredOwned<'d, MergeFacts>,
}

impl Merged<'_> {
    /// Only after merging all replicas can replay tell whether every event of a match was placed.
    pub(crate) fn confirmed(&self) -> Vec<String> {
        let Some(sourced) = self
            .state
            .as_ref()
            .filter(|_| !self.facts.matched.is_empty())
        else {
            return Vec::new();
        };
        let state = sourced.state();
        let all = sourced.projection().event_ids();
        // A bad copy at another path has its own diagnostic and need not affect the placed event.
        let ignored = state
            .integrity()
            .iter()
            .filter(|issue| issue.origin.is_none());
        let blocked: HashSet<_> = state
            .pending()
            .iter()
            .copied()
            .chain(ignored.filter_map(|issue| issue.event))
            .collect();
        self.facts
            .matched
            .iter()
            .filter(|events| {
                events
                    .iter()
                    .all(|id| all.contains(id) && !blocked.contains(id))
            })
            .filter_map(|events| events.first().map(ToString::to_string))
            .collect()
    }

    pub(crate) fn is_current(&self, ws: &Workspace) -> bool {
        self.state
            .as_ref()
            .is_some_and(|sourced| sourced.is_current(ws))
    }
}

pub(crate) struct MergeError<'d> {
    pub error: Error,
    pub unwritten: Option<Box<DeferredGuard<'d, Sourced>>>,
    pub progress: MergeProgress,
}

#[derive(Default)]
pub(crate) struct MergeFacts {
    pub remote_counts: HashMap<String, usize>,
    pub forks: Vec<String>,
    pub matched: Vec<Vec<EventId>>,
    pub confirmed_pending: Vec<PathBuf>,
    #[cfg(test)]
    pub(crate) drop_probe: Option<crate::tx::DropProbe>,
}

impl MergeFacts {
    pub(crate) fn is_empty(&self) -> bool {
        let empty = self.remote_counts.is_empty()
            && self.forks.is_empty()
            && self.matched.is_empty()
            && self.confirmed_pending.is_empty();
        #[cfg(test)]
        let empty = empty && self.drop_probe.is_none();
        empty
    }
}
