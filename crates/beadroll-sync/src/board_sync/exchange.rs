use beadroll_git::{Deadline, Oid};
use beadroll_store::{BoardBinding, BoardStore};

use super::BoardValidator;
use super::ack::{ExchangeAccum, TipChange};
use super::on_store::{LockWait, OnStore};
use super::protocol::{self, Ended};
use super::pull::{BoardPublication, SeededTip, recover_pending_rekey_under_transport};
use super::remote::BoardRemote;
use super::transport::Transport;
use crate::effects::{completed, suspended};
use crate::error::Error;
use crate::link::{Git, SyncDirection};

pub use super::ack::{BoardExchangeFailure, BoardExchangeOutcome};

fn exchange_conflict_error(store: &BoardStore, remote: &dyn BoardRemote) -> Error {
    Error::SyncConflict(format!(
        "the remote board kept moving; run `{}` again{}",
        store.sync_command(),
        remote.conflict_detail()
    ))
}

fn uncertain_push_error(store: &BoardStore, message: &str) -> Error {
    Error::RemoteUnreachable(format!(
        "the push did not complete; nothing was lost, run `{}` again \
         once the cause is fixed: {message}",
        store.sync_command()
    ))
}

fn refused_push_error(binding: &BoardBinding, message: &str) -> Error {
    Error::RemoteRefused(format!(
        "the remote refuses bead's update of {}; nothing was lost, and retrying will not \
         help until the remote allows it: {message}",
        binding.ref_name
    ))
}

pub fn exchange_board<V: BoardValidator>(
    store: &BoardStore,
    validator: &mut V,
    seeded: Option<SeededTip>,
    lock_deadline: Deadline,
) -> Result<BoardExchangeOutcome<V::State>, Box<BoardExchangeFailure>> {
    exchange_board_observed(store, validator, seeded, lock_deadline, |_, _| {})
}

/// `exchange_board`, showing `observe` the state each round validated.
pub(crate) fn exchange_board_observed<V: BoardValidator>(
    store: &BoardStore,
    validator: &mut V,
    seeded: Option<SeededTip>,
    lock_deadline: Deadline,
    observe: impl FnMut(&BoardBinding, Option<&V::State>),
) -> Result<BoardExchangeOutcome<V::State>, Box<BoardExchangeFailure>> {
    exchange_board_by(&Git, store, validator, seeded, lock_deadline, observe)
}

pub(super) fn exchange_board_by<V: BoardValidator>(
    by: &dyn Transport,
    store: &BoardStore,
    validator: &mut V,
    seeded: Option<SeededTip>,
    lock_deadline: Deadline,
    observe: impl FnMut(&BoardBinding, Option<&V::State>),
) -> Result<BoardExchangeOutcome<V::State>, Box<BoardExchangeFailure>> {
    let mut acc = ExchangeAccum::default();
    let waits = LockWait::Until(lock_deadline);
    let (deadline, cancel) = waits.limits(store);
    let transport_lock = match store.lock_transport(deadline, cancel) {
        Ok(lock) => lock,
        Err(err) => return Err(acc.fail(err.into(), BoardPublication::Unconfirmed, None)),
    };
    if let Err(err) =
        recover_pending_rekey_under_transport(store, &transport_lock, deadline, cancel)
    {
        return Err(acc.fail(err, BoardPublication::Unconfirmed, None));
    }
    let direction = SyncDirection::Exchange;
    let mut remote = match by.open(&transport_lock, direction) {
        Ok(remote) => remote,
        Err(err) => {
            acc.binding = Some(transport_lock.binding().clone());
            return Err(acc.fail(err, BoardPublication::Unconfirmed, None));
        }
    };
    let on = OnStore::new(
        &transport_lock,
        &mut *remote,
        validator,
        observe,
        waits,
        direction,
    );
    on.exchange(seeded)
}

impl<V, O> OnStore<'_, V, O>
where
    V: BoardValidator,
    O: FnMut(&BoardBinding, Option<&V::State>),
{
    pub(super) fn exchange(
        mut self,
        seeded: Option<SeededTip>,
    ) -> Result<BoardExchangeOutcome<V::State>, Box<BoardExchangeFailure>> {
        let last_seen = self.remote.last_seen();
        let seeded = seeded.filter(|seed| seed.matches(&self.binding));
        let ended = completed(protocol::exchange(&mut self, seeded));
        self.finish(ended, last_seen.as_ref())
    }
}

impl<V: BoardValidator, O> OnStore<'_, V, O> {
    fn finish(
        self,
        ended: Option<Ended<V::State>>,
        initial_tip: Option<&Oid>,
    ) -> Result<BoardExchangeOutcome<V::State>, Box<BoardExchangeFailure>> {
        let Some(ended) = ended else {
            let rebuilt = self.remote.rebuilt();
            return Err((self.acc).fail(suspended(), BoardPublication::Unknown, rebuilt));
        };
        let publication = ended.publication();
        let env = &self.store.workspace().settings.git;
        let error = match ended {
            Ended::Unchanged {
                tip,
                state,
                attempts,
            } => {
                let change = if initial_tip == Some(&tip) {
                    TipChange::Same
                } else {
                    TipChange::Advanced
                };
                let seen = (tip, self.binding);
                return (self.acc).finish(self.remote, env, attempts, change, state, seen);
            }
            Ended::Pushed {
                ready,
                state,
                attempts,
            } => {
                let change = TipChange::Pushed(ready.pushed);
                let accepted = (ready.attempt.commit_oid, self.binding);
                return (self.acc).finish(self.remote, env, attempts, change, state, accepted);
            }
            Ended::Failed { error, .. } => error,
            Ended::Refused(message) => refused_push_error(&self.binding, &message),
            Ended::Uncertain(message) => uncertain_push_error(self.store, &message),
            Ended::Contended => exchange_conflict_error(self.store, self.remote),
        };
        Err(self.acc.fail(error, publication, self.remote.rebuilt()))
    }
}
