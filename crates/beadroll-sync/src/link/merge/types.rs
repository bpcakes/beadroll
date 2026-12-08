use std::collections::HashMap;
use std::path::PathBuf;

use beadroll_core::json::Value;
use beadroll_store::{Sourced, Workspace};

use crate::error::Error;
use crate::tx::{DeferredGuard, DeferredOwned};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum MergeProgress {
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
    pub confirmed: Vec<String>,
    pub confirmed_events: Vec<Value>,
    pub confirmed_pending: Vec<PathBuf>,
    #[cfg(test)]
    pub(crate) drop_probe: Option<crate::tx::DropProbe>,
}

impl MergeFacts {
    pub(crate) fn is_empty(&self) -> bool {
        let empty = self.remote_counts.is_empty()
            && self.forks.is_empty()
            && self.confirmed.is_empty()
            && self.confirmed_events.is_empty()
            && self.confirmed_pending.is_empty();
        #[cfg(test)]
        let empty = empty && self.drop_probe.is_none();
        empty
    }
}
