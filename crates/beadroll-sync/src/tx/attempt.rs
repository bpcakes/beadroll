use beadroll_core::id::EventId;
use beadroll_core::json::Object;
use beadroll_core::op::OpName;
use beadroll_core::state::State;

use super::{Emitter, Minted, Tx};
use crate::Error;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Route {
    Journal,
    Attempt,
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
        emitter.route = Route::Attempt;
        Ok((state, emitter))
    }

    pub fn mint(&self) -> Minted {
        self.tx.mint()
    }

    pub fn emit(
        &mut self,
        op: OpName,
        issue: Option<&str>,
        data: Object,
        event_id: Option<Minted>,
    ) -> Result<EventId, Error> {
        if super::names_parent(op, &data) {
            self.tx.judge_parent(op, &data)?;
        }
        let mut emitter = self.tx.emitter();
        emitter.route = Route::Attempt;
        emitter.emit(op, issue, data, event_id)
    }
}
