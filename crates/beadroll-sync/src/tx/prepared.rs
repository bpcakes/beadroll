use beadroll_core::id::ReplicaId;
use beadroll_core::journal::JournalOrder;
use beadroll_core::json::Value;
use beadroll_core::projection::Record;
use beadroll_store::{Workspace, append_events};

use super::deferred::{Deferred, DeferredGuard};
use super::{Spent, Tx};
use crate::Error;

pub(crate) struct PreparedWrite<'d> {
    replica: ReplicaId,
    pub(crate) ownership: Vec<Value>,
    pub(super) emitted: std::vec::IntoIter<Record>,
    deferred: &'d Deferred,
}

impl Tx<'_> {
    pub(crate) fn prepare<'d>(
        mut self,
        deferred: &'d Deferred,
    ) -> (PreparedWrite<'d>, DeferredGuard<'d, Spent>) {
        self.deferred = None;
        deferred.defer_created(std::mem::take(&mut self.created));
        (
            PreparedWrite {
                replica: self.replica,
                ownership: std::mem::take(&mut self.ownership),
                emitted: std::mem::take(&mut self.emitted).into_iter(),
                deferred,
            },
            deferred.hold_spent(Spent {
                materialized: std::mem::take(&mut self.materialized),
            }),
        )
    }
}

impl PreparedWrite<'_> {
    pub(crate) fn has_writes(&self) -> bool {
        self.emitted
            .as_slice()
            .iter()
            .any(|record| record.order == JournalOrder::Sequenced)
            || !self.ownership.is_empty()
    }

    pub(crate) fn append(&mut self, ws: &Workspace) -> Result<bool, Error> {
        let sequenced = self
            .emitted
            .as_slice()
            .iter()
            .any(|record| record.order == JournalOrder::Sequenced);
        if sequenced {
            let pending = (&mut self.emitted)
                .filter(|record| record.order == JournalOrder::Sequenced)
                .map(|record| record.value);
            append_events(ws, self.replica, pending)?;
        }
        Ok(sequenced)
    }
}

impl Drop for PreparedWrite<'_> {
    fn drop(&mut self) {
        self.deferred
            .defer_records(std::mem::take(&mut self.emitted));
        self.deferred
            .defer_values(std::mem::take(&mut self.ownership));
    }
}
