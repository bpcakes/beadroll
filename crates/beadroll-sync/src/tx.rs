mod attempt;
mod deferred;
mod emitter;
mod heads;
mod materialized;
mod minted;
mod prepared;
mod writes;

#[cfg(test)]
mod tests;
#[cfg(test)]
pub(crate) use tests::DropProbe;

use std::collections::HashMap;

use beadroll_core::id::{EventId, ReplicaId};
use beadroll_core::journal::JournalOrder;
use beadroll_core::json::{Object, Value};
use beadroll_core::op::OpName;
use beadroll_core::projection::{Projection, Record};
use beadroll_core::state::State;
use beadroll_store::{Actor, Sourced, Workspace, capture_where, ensure_replica_id};

use crate::error::Error;
use crate::link::Merged;
pub use attempt::{Attempt, OwnershipAttempt};
use deferred::unlocked_projection;
pub(crate) use deferred::{
    Deferrable, Deferred, DeferredGuard, DeferredOwned, HeldJournal, Kept, with_lock_deferred,
    with_lock_keeping,
};
pub use emitter::Emitter;
pub(crate) use emitter::{Made, names_parent, parent_problem};
use heads::Heads;
use materialized::Materialized;
pub use minted::Minted;

pub(crate) use writes::{SweptPending, confirm_ownership};
pub use writes::{locked, writing, writing_spent, writing_state};

pub(crate) const OWNERSHIP: [OpName; 2] = [OpName::Claim, OpName::Release];

#[derive(Debug)]
pub struct Tx<'a> {
    ws: &'a Workspace,
    deferred: Option<&'a Deferred>,
    actor: Value,
    replica: ReplicaId,
    materialized: Materialized,
    heads: Heads,
    waits: bool,
    broken: bool,
    predecessor: Option<EventId>,
    predecessor_waits: bool,
    emitted: Vec<Record>,
    created: HashMap<EventId, usize>,
    place: Option<Value>,
    ownership: OwnershipAttempt,
    writable: bool,
}

impl<'a> Tx<'a> {
    pub fn new(ws: &'a Workspace, actor: &Actor) -> Result<Tx<'a>, Error> {
        let loaded = unlocked_projection(ws)?;
        let replica = ensure_replica_id(&ws.settings)?;
        let place = capture_where(ws)?;
        Ok(Tx::from_parts(ws, actor, replica, place, loaded, None))
    }

    pub(crate) fn new_deferred(
        ws: &'a Workspace,
        actor: &Actor,
        deferred: &'a Deferred,
    ) -> Result<Tx<'a>, Error> {
        let loaded = deferred.projection(ws)?;
        Tx::from_deferred(ws, actor, loaded, deferred, |projection| projection)
    }

    pub(crate) fn on_merged(
        ws: &'a Workspace,
        actor: &Actor,
        merged: Merged<'a>,
        deferred: &'a Deferred,
    ) -> Result<Tx<'a>, Error> {
        if !merged.is_current(ws) {
            return Tx::new_deferred(ws, actor, deferred);
        }
        Tx::from_deferred(ws, actor, merged.state, deferred, Sourced::into_projection)
    }

    fn from_deferred<T: Deferrable>(
        ws: &'a Workspace,
        actor: &Actor,
        held: DeferredGuard<'a, T>,
        deferred: &'a Deferred,
        into_projection: impl FnOnce(T) -> Projection,
    ) -> Result<Tx<'a>, Error> {
        let replica = ensure_replica_id(&ws.settings)?;
        let place = capture_where(ws)?;
        let projection = held.into_tx_projection(into_projection)?;
        Ok(Tx::from_parts(
            ws,
            actor,
            replica,
            place,
            projection,
            Some(deferred),
        ))
    }

    fn from_parts(
        ws: &'a Workspace,
        actor: &Actor,
        replica: ReplicaId,
        place: Option<Value>,
        projection: Projection,
        deferred: Option<&'a Deferred>,
    ) -> Tx<'a> {
        let causes = projection.causes_for(replica.as_str());
        Tx {
            ws,
            deferred,
            actor: actor.value.clone(),
            replica,
            heads: Heads::new(causes.ids),
            waits: causes.waits,
            broken: causes.broken,
            predecessor: causes.predecessor,
            predecessor_waits: causes.predecessor_waits,
            materialized: Materialized::projected(projection),
            emitted: Vec::new(),
            created: HashMap::new(),
            place,
            ownership: OwnershipAttempt::default(),
            writable: actor.writable,
        }
    }

    pub fn state(&mut self) -> Result<&State, Error> {
        self.materialized
            .ensure(self.ws, self.replica, self.emitted.iter(), self.deferred)?;
        self.materialized.state()
    }

    pub fn hydrate(&mut self, uids: impl IntoIterator<Item = EventId>) -> Result<&State, Error> {
        self.materialized.hydrate(
            self.ws,
            self.replica,
            self.emitted.iter(),
            uids,
            self.deferred,
        )?;
        self.materialized.state()
    }

    fn judge_parent(&mut self, op: OpName, data: &Object) -> Result<(), Error> {
        if self.materialized.state().is_err() {
            self.state()?;
        }
        parent_problem(self.made(), &self.created, op, data)
    }

    fn made(&self) -> Made<'_> {
        Made {
            state: self.materialized.state().ok(),
            applied: self.materialized.applied(),
        }
    }

    /// ```compile_fail
    /// fn elsewhere(tx: &mut beadroll_sync::Tx<'_>) {
    ///     tx.replica = beadroll_core::id::ReplicaId::from_u32(0xbb02);
    /// }
    /// ```
    pub fn replica(&self) -> ReplicaId {
        self.replica
    }

    /// ```compile_fail
    /// fn unmake(tx: &mut beadroll_sync::Tx<'_>) {
    ///     tx.ownership.clear();
    /// }
    /// ```
    pub fn ownership(&self) -> &OwnershipAttempt {
        &self.ownership
    }

    pub fn mint(&self) -> Minted {
        Minted::new(self.ws)
    }

    pub fn emit(
        &mut self,
        op: OpName,
        issue: Option<EventId>,
        data: Object,
        event_id: Option<Minted>,
    ) -> Result<EventId, Error> {
        if names_parent(op, &data) {
            self.judge_parent(op, &data)?;
        }
        self.emitter().emit(op, issue, data, event_id)
    }

    fn emitter(&mut self) -> Emitter<'_> {
        Emitter {
            ws: self.ws,
            actor: &self.actor,
            replica: self.replica,
            heads: &mut self.heads,
            emitted: &mut self.emitted,
            created: &mut self.created,
            waits: &mut self.waits,
            broken: self.broken,
            predecessor: &mut self.predecessor,
            predecessor_waits: self.predecessor_waits,
            place: &self.place,
            ownership: &mut self.ownership,
            order: JournalOrder::Sequenced,
            writable: self.writable,
            known: None,
        }
    }

    pub fn lend(&mut self) -> Result<(&State, Emitter<'_>), Error> {
        self.state()?;
        let Tx {
            ws,
            actor,
            replica,
            materialized,
            heads,
            emitted,
            created,
            waits,
            predecessor,
            predecessor_waits,
            broken,
            place,
            ownership,
            writable,
            ..
        } = self;
        let state = materialized.state()?;
        let applied = materialized.applied();
        let emitter = Emitter {
            ws,
            actor,
            replica: *replica,
            heads,
            emitted,
            created,
            waits,
            predecessor,
            predecessor_waits: *predecessor_waits,
            broken: *broken,
            place,
            ownership,
            order: JournalOrder::Sequenced,
            writable: *writable,
            known: Some(Made {
                state: Some(state),
                applied,
            }),
        };
        Ok((state, emitter))
    }

    pub fn into_state(mut self) -> Result<State, Error> {
        self.state()?;
        std::mem::take(&mut self.materialized).into_state()
    }
}

impl Drop for Tx<'_> {
    fn drop(&mut self) {
        if let Some(deferred) = self.deferred {
            deferred.defer_materialized(std::mem::take(&mut self.materialized));
            deferred.defer_records(std::mem::take(&mut self.emitted).into_iter());
            deferred.defer_attempt(std::mem::take(&mut self.ownership));
            deferred.defer_created(std::mem::take(&mut self.created));
        }
    }
}

#[derive(Debug, Default)]
pub struct Spent {
    materialized: Materialized,
}

impl Spent {
    pub(crate) fn from_projection(projection: Projection) -> Self {
        Self {
            materialized: Materialized::projected(projection),
        }
    }

    pub fn is_empty(&self) -> bool {
        matches!(self.materialized, Materialized::ReplayNeeded)
    }

    pub(crate) fn unmodified_projection(&self) -> Option<&Projection> {
        match &self.materialized {
            Materialized::Projected {
                applied: 0,
                projection,
                ..
            } => Some(projection),
            _ => None,
        }
    }

    pub fn state(&self) -> Option<&State> {
        self.materialized.state().ok()
    }
}
