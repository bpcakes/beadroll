use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;

use beadroll_core::id::EventId;
use beadroll_store::{FileMode, Sourced, Workspace, write_atomic};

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
    /// Only after merging all replicas can replay tell whether every event of a batch applied.
    fn applied(&self, events: &[EventId]) -> Result<bool, Error> {
        let Some(sourced) = self.state.as_ref() else {
            return Ok(false);
        };
        let projection = sourced.projection_for_confirmation()?;
        Ok(!events.is_empty() && events.iter().all(|&id| projection.applied(id)))
    }

    pub(crate) fn require_applied(&self, events: &[EventId]) -> Result<(), Error> {
        if self.applied(events)? {
            return Ok(());
        }
        Err(Error::InvalidAcceptedAttempt(
            "replay could not apply every event of the accepted attempt".to_owned(),
        ))
    }

    pub(crate) fn require_sent_applied(&self, sent: &[u8]) -> Result<(), Error> {
        let events = super::attempt::matched_events(sent).unwrap_or_default();
        self.require_applied(&events)
    }

    pub(crate) fn confirmed(&self) -> Result<Vec<String>, Error> {
        let mut confirmed = Vec::new();
        for events in &self.facts.matched {
            if let Some(first) = events.first()
                && self.applied(events)?
            {
                confirmed.push(first.to_string());
            }
        }
        Ok(confirmed)
    }

    pub(crate) fn drop_confirmed_pending(&self) -> Result<(), Error> {
        let mut first = None;
        for path in &self.facts.confirmed_pending {
            if let Err(error) = beadroll_store::remove(path)
                && first.is_none()
            {
                first = Some(error.into());
            }
        }
        match first {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    pub(crate) fn retire_reported(&self, ws: &Workspace) -> Result<(), Error> {
        let damaged = &self.facts.damaged_pending;
        for (retired, path) in damaged.keys().enumerate() {
            if let Err(error) = beadroll_store::remove(path) {
                // Sync returns no confirmations on failure. Restore any already retired twins.
                let mut first = None;
                for (prior, bytes) in damaged.iter().take(retired) {
                    if let Err(failure) =
                        write_atomic(prior, bytes, FileMode::Private, &ws.settings.failpoints)
                    {
                        first.get_or_insert(failure);
                    }
                }
                return Err(match first {
                    Some(restore) => Error::WithHint {
                        source: Box::new(error.into()),
                        hint: format!("could not restore pending confirmation: {restore}"),
                    },
                    None => error.into(),
                });
            }
        }
        Ok(())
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
    pub intact_pending: Vec<PathBuf>,
    pub damaged_pending: BTreeMap<PathBuf, Vec<u8>>,
    pub confirmed_pending: Vec<PathBuf>,
    #[cfg(test)]
    pub(crate) drop_probe: Option<crate::tx::DropProbe>,
}

impl MergeFacts {
    pub(crate) fn is_empty(&self) -> bool {
        let empty = self.remote_counts.is_empty()
            && self.forks.is_empty()
            && self.matched.is_empty()
            && self.intact_pending.is_empty()
            && self.damaged_pending.is_empty()
            && self.confirmed_pending.is_empty();
        #[cfg(test)]
        let empty = empty && self.drop_probe.is_none();
        empty
    }
}
