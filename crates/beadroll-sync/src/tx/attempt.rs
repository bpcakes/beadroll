use beadroll_core::id::EventId;
use beadroll_core::journal::JournalOrder;
use beadroll_core::json::{Object, Value};
use beadroll_core::op::OpName;
use beadroll_core::state::State;
use beadroll_store::AttemptPayload;

use super::{Emitter, Minted, Tx};
use crate::{AttemptEvent, Error};

#[derive(Debug, Default)]
pub struct OwnershipAttempt {
    events: Vec<Value>,
    summary: Vec<AttemptEvent>,
}

impl OwnershipAttempt {
    pub(super) fn push(&mut self, event: AttemptEvent, value: Value) {
        if event.op != OpName::Init {
            self.summary.push(event);
        }
        self.events.push(value);
    }

    pub fn is_empty(&self) -> bool {
        self.events.is_empty()
    }

    pub fn summary(&self) -> &[AttemptEvent] {
        &self.summary
    }

    pub fn payload(&self) -> Result<AttemptPayload<'_>, Error> {
        Ok(AttemptPayload::parse(&self.events)?)
    }
}

pub struct Attempt<'t, 'w> {
    tx: &'t mut Tx<'w>,
}

impl<'w> Tx<'w> {
    pub fn attempt(&mut self) -> Attempt<'_, 'w> {
        Attempt { tx: self }
    }
}

impl Attempt<'_, '_> {
    pub fn state(&mut self) -> Result<&State, Error> {
        self.tx.state()
    }

    pub fn lend(&mut self) -> Result<(&State, Emitter<'_>), Error> {
        let (state, mut emitter) = self.tx.lend()?;
        emitter.order = JournalOrder::Attempt;
        Ok((state, emitter))
    }

    pub fn mint(&self) -> Minted {
        self.tx.mint()
    }

    pub fn emit(
        &mut self,
        op: OpName,
        issue: Option<EventId>,
        data: Object,
        event_id: Option<Minted>,
    ) -> Result<EventId, Error> {
        if super::names_parent(op, &data) {
            self.tx.judge_parent(op, &data)?;
        }
        let mut emitter = self.tx.emitter();
        emitter.order = JournalOrder::Attempt;
        emitter.emit(op, issue, data, event_id)
    }
}
