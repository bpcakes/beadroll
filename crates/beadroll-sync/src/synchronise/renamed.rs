use std::collections::HashMap;

use beadroll_core::id::EventId;
use beadroll_core::json::Value;
use beadroll_core::state::{Keys, Rename, State};
use beadroll_store::{Sourced, Workspace};

use super::SyncReport;

#[derive(Debug)]
pub(crate) enum RenameBaseline {
    Skip,
    Pending,
    Captured(KeysBefore),
}

impl RenameBaseline {
    pub(crate) fn for_report(report: SyncReport) -> Self {
        match report {
            SyncReport::Skip => Self::Skip,
            SyncReport::Collect => Self::Pending,
        }
    }

    pub(crate) fn needs_initial_projection(&self) -> bool {
        matches!(self, Self::Pending)
    }

    pub(crate) fn is_captured(&self) -> bool {
        matches!(self, Self::Captured(_))
    }

    pub(crate) fn capture_before_write(&mut self, ws: &Workspace, found: Sourced) {
        if !matches!(self, Self::Pending) {
            return;
        }
        ws.settings.failpoints.hit("sync.keys-before");
        let state = found.into_projection().into_state();
        *self = Self::Captured(KeysBefore::taken(state));
    }

    pub(crate) fn unsettle(&mut self) {
        if let Self::Captured(before) = self {
            before.unsettle();
        }
    }

    pub(crate) fn on_retry(&mut self, ws: &Workspace, began: Option<Sourced>) {
        match self {
            Self::Skip => {}
            Self::Captured(before) => before.unsettle(),
            Self::Pending => {
                if let Some(began) = began {
                    ws.settings.failpoints.hit("sync.keys-before");
                    let mut before = KeysBefore::taken(began.into_projection().into_state());
                    before.unsettle();
                    *self = Self::Captured(before);
                }
            }
        }
    }

    pub(super) fn renamed(&self, state: &State) -> Vec<Value> {
        match self {
            Self::Captured(before) => renamed_by_merge(state, Some(before)),
            Self::Skip | Self::Pending => Vec::new(),
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct KeysBefore {
    keys: Keys,
    renames: Vec<Rename>,
    unsettled: bool,
}

impl KeysBefore {
    pub(crate) fn taken(state: State) -> KeysBefore {
        let (keys, renames) = state.into_keys();
        KeysBefore {
            keys,
            renames,
            unsettled: false,
        }
    }

    pub(crate) fn unsettle(&mut self) {
        self.unsettled = true;
    }
}

pub(super) fn renamed_by_merge(state: &State, before: Option<&KeysBefore>) -> Vec<Value> {
    let Some(before) = before else {
        return Vec::new();
    };
    if !before.unsettled && state.renames().starts_with(&before.renames) {
        return (state.renames()[before.renames.len()..].iter())
            .map(|rename| Value::from(rename.to_value()))
            .collect();
    }
    let moved: HashMap<EventId, &str> = (before.keys.iter())
        .filter(|(key, uid)| {
            state
                .issue(**uid)
                .is_some_and(|issue| issue.key() != key.as_str())
        })
        .map(|(key, uid)| (*uid, key.as_str()))
        .collect();
    if moved.is_empty() {
        return (state.renames().iter())
            .filter(|rename| before.keys.get(&rename.to) != Some(&rename.uid))
            .map(|rename| Value::from(rename.to_value()))
            .collect();
    }
    let mut renames = state.renames().iter().peekable();
    let mut changed = Vec::new();
    for issue in state.issues() {
        let (uid, now) = (issue.uid(), issue.key());
        let renamed = renames.next_if(|rename| rename.uid == uid);
        let rename = match moved.get(&uid) {
            Some(had) => Rename {
                from: (*had).to_owned(),
                to: now.to_owned(),
                replica: issue.origin_machine().to_owned(),
                uid,
            },
            None if before.keys.get(now) == Some(&uid) => continue,
            None => match renamed {
                Some(rename) => (*rename).clone(),
                None => continue,
            },
        };
        changed.push(Value::from(rename.to_value()));
    }
    changed
}
