use beadroll_core::id::ReplicaId;
use beadroll_core::journal::JournalOrder;
use beadroll_core::projection::Record;
use beadroll_store::{Workspace, append_events};

use super::deferred::{Deferred, DeferredGuard};
use super::{OwnershipAttempt, Spent, Tx};
use crate::Error;

pub(crate) struct PreparedWrite<'d> {
    replica: ReplicaId,
    pub(crate) ownership: OwnershipAttempt,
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
    pub(super) fn has_writes(&self) -> bool {
        !self.emitted.as_slice().is_empty()
    }

    pub(super) fn write_local(&mut self, ws: &Workspace) -> Result<(), Error> {
        let ownership = if self.ownership.is_empty() {
            None
        } else {
            let payload = self.ownership.payload()?;
            Some((payload.confirmed(ws).check(ws)?, payload))
        };
        append_sequenced(ws, self.replica, &mut self.emitted)?;
        if let Some((target, payload)) = ownership {
            target.write(ws, payload.events())?;
            ws.record_commit();
        }
        Ok(())
    }

    pub(crate) fn append(&mut self, ws: &Workspace) -> Result<bool, Error> {
        append_sequenced(ws, self.replica, &mut self.emitted)
    }
}

fn append_sequenced(
    ws: &Workspace,
    replica: ReplicaId,
    emitted: &mut std::vec::IntoIter<Record>,
) -> Result<bool, Error> {
    let sequenced = emitted
        .as_slice()
        .iter()
        .any(|record| record.order == JournalOrder::Sequenced);
    if sequenced {
        let pending = emitted
            .filter(|record| record.order == JournalOrder::Sequenced)
            .map(|record| record.value);
        append_events(ws, replica, pending)?;
    }
    Ok(sequenced)
}

impl Drop for PreparedWrite<'_> {
    fn drop(&mut self) {
        self.deferred
            .defer_records(std::mem::take(&mut self.emitted));
        self.deferred
            .defer_attempt(std::mem::take(&mut self.ownership));
    }
}
