mod guards;

use std::any::Any;
use std::cell::RefCell;
use std::collections::HashMap;

use beadroll_core::board::{BoardJournal, BoardProjection};
use beadroll_core::id::EventId;
use beadroll_core::projection::{Projection, Record};
use beadroll_git::{Cancel, Deadline};
use beadroll_store::{
    BoardStore, BoardWsLock, Sourced, Workspace, WorkspaceLock, load_board_projection_locked_into,
    projection, projection_sourced,
};

pub use guards::BoardValidated;
pub(crate) use guards::{
    DeferredAny, DeferredGuard, DeferredOwned, DeferredSlot, HeldBoardJournal, HeldJournal,
    KeepSlot, Kept, Probe,
};

use super::materialized::Materialized;
use super::{OwnershipAttempt, Spent};
use crate::error::Error;
use crate::link::MergeFacts;

enum DeferredItem {
    Projection {
        _value: Box<Projection>,
    },
    Sourced {
        sourced: Box<Sourced>,
        probe: Probe,
    },
    BoardProjection {
        _value: Box<BoardProjection>,
        _probe: Probe,
    },
    BoardJournal {
        _value: Box<BoardJournal>,
        _probe: Probe,
    },
    Opaque {
        _value: Box<dyn Any>,
    },
    Facts {
        _value: MergeFacts,
    },
    Counts {
        _value: HashMap<String, usize>,
    },
    Materialized {
        _value: Materialized,
    },
    Records {
        _value: std::vec::IntoIter<Record>,
    },
    Attempt {
        _value: OwnershipAttempt,
    },
    Created {
        _value: HashMap<EventId, usize>,
    },
    Spent {
        _value: Spent,
    },
    Journal {
        _value: Box<beadroll_core::journal::Journal>,
    },
}

pub(crate) trait Deferrable: Sized {
    fn defer_into(self, deferred: &Deferred, probe: Probe);
}

impl Deferrable for Projection {
    fn defer_into(self, deferred: &Deferred, _probe: Probe) {
        deferred.push(DeferredItem::Projection {
            _value: Box::new(self),
        });
    }
}

impl Deferrable for Sourced {
    fn defer_into(self, deferred: &Deferred, probe: Probe) {
        deferred.push(DeferredItem::Sourced {
            sourced: Box::new(self),
            probe,
        });
    }
}

impl Deferrable for BoardProjection {
    fn defer_into(self, deferred: &Deferred, probe: Probe) {
        deferred.push(DeferredItem::BoardProjection {
            _value: Box::new(self),
            _probe: probe,
        });
    }
}

impl Deferrable for MergeFacts {
    fn defer_into(self, deferred: &Deferred, _probe: Probe) {
        if !self.is_empty() {
            deferred.push(DeferredItem::Facts { _value: self });
        }
    }
}

impl Deferrable for HashMap<String, usize> {
    fn defer_into(self, deferred: &Deferred, _probe: Probe) {
        if !self.is_empty() {
            deferred.push(DeferredItem::Counts { _value: self });
        }
    }
}

impl Deferrable for Spent {
    fn defer_into(self, deferred: &Deferred, _probe: Probe) {
        if !self.is_empty() {
            deferred.push(DeferredItem::Spent { _value: self });
        }
    }
}

#[derive(Default)]
pub(crate) struct Deferred {
    items: RefCell<Vec<DeferredItem>>,
}

impl std::fmt::Debug for Deferred {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Deferred").finish_non_exhaustive()
    }
}

impl Deferred {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn detached() -> Self {
        Self::default()
    }

    fn push(&self, item: DeferredItem) {
        self.items.borrow_mut().push(item);
    }

    pub(crate) fn clear(&self) {
        let dropped = std::mem::take(&mut *self.items.borrow_mut());
        drop(dropped);
    }

    pub(crate) fn defer_any<T: 'static>(&self, value: T) {
        self.push(DeferredItem::Opaque {
            _value: Box::new(value),
        });
    }

    pub(crate) fn hold_any<T: Default + 'static>(&self, value: T) -> DeferredAny<'_, T> {
        DeferredAny::new(self, value)
    }

    pub(crate) fn hold_slot<T: 'static>(&self, value: T) -> DeferredSlot<'_, T> {
        DeferredSlot::new(self, value)
    }

    pub(crate) fn projection(
        &self,
        ws: &Workspace,
    ) -> Result<DeferredGuard<'_, Projection>, Error> {
        Ok(DeferredGuard::new(self, projection(ws)?, Probe::none()))
    }

    pub(crate) fn projection_sourced(
        &self,
        ws: &Workspace,
    ) -> Result<DeferredGuard<'_, Sourced>, Error> {
        let sourced = projection_sourced(ws)?;
        #[cfg(test)]
        let probe = Probe::of(crate::link::merge_drop_probe(ws));
        #[cfg(not(test))]
        let probe = Probe::none();
        Ok(DeferredGuard::new(self, sourced, probe))
    }

    pub(crate) fn board_projection_locked(
        &self,
        lock: &BoardWsLock<'_>,
    ) -> Result<DeferredGuard<'_, BoardProjection>, Error> {
        let (guard, _cache_err) = self.board_projection_locked_report(lock)?;
        Ok(guard)
    }

    pub(crate) fn board_projection_locked_report(
        &self,
        lock: &BoardWsLock<'_>,
    ) -> Result<
        (
            DeferredGuard<'_, BoardProjection>,
            Option<beadroll_store::Error>,
        ),
        Error,
    > {
        let mut held = self.hold_board_journal(BoardJournal::new(), lock.store());
        let Some(journal) = held.as_mut() else {
            return Err(Error::Validation(
                "missing deferred board journal".to_owned(),
            ));
        };
        let (projection, cache_error) = load_board_projection_locked_into(lock, journal)?;
        drop(held);
        let guard = DeferredGuard::new(self, projection, board_probe_for(lock.store()));
        Ok((guard, cache_error))
    }

    pub(crate) fn hold_board_journal(
        &self,
        journal: BoardJournal,
        store: &BoardStore,
    ) -> HeldBoardJournal<'_> {
        HeldBoardJournal::new(journal, self, board_journal_probe_for(store))
    }

    pub(crate) fn replay_board_journal(
        &self,
        held: HeldBoardJournal<'_>,
        store: &BoardStore,
    ) -> DeferredGuard<'_, BoardProjection> {
        let (journal, probe) = held.take_for_replay();
        let proj = journal.replay();
        self.defer_board_journal_with_probe(journal, probe);
        DeferredGuard::new(self, proj, board_probe_for(store))
    }

    pub(crate) fn hold_owned<T: Default + Deferrable>(&self, value: T) -> DeferredOwned<'_, T> {
        DeferredOwned::new(self, value)
    }

    pub(super) fn hold_spent(&self, spent: Spent) -> DeferredGuard<'_, Spent> {
        DeferredGuard::new(self, spent, Probe::none())
    }

    pub(super) fn defer_materialized(&self, materialized: Materialized) {
        if !matches!(materialized, Materialized::ReplayNeeded) {
            self.push(DeferredItem::Materialized {
                _value: materialized,
            });
        }
    }

    pub(super) fn defer_records(&self, records: std::vec::IntoIter<Record>) {
        if records.len() > 0 {
            self.push(DeferredItem::Records { _value: records });
        }
    }

    pub(super) fn defer_attempt(&self, attempt: OwnershipAttempt) {
        if !attempt.is_empty() {
            self.push(DeferredItem::Attempt { _value: attempt });
        }
    }

    pub(super) fn defer_created(&self, created: HashMap<EventId, usize>) {
        if !created.is_empty() {
            self.push(DeferredItem::Created { _value: created });
        }
    }

    pub(crate) fn defer_journal(&self, journal: beadroll_core::journal::Journal) {
        self.push(DeferredItem::Journal {
            _value: Box::new(journal),
        });
    }

    pub(super) fn defer_board_journal_with_probe(&self, journal: BoardJournal, probe: Probe) {
        self.push(DeferredItem::BoardJournal {
            _value: Box::new(journal),
            _probe: probe,
        });
    }

    #[cfg(test)]
    pub(crate) fn deferred_journals(&self) -> usize {
        self.items
            .borrow()
            .iter()
            .filter(|item| matches!(item, DeferredItem::Journal { .. }))
            .count()
    }

    pub(crate) fn take_sourced(&mut self) -> Option<Sourced> {
        let items = self.items.get_mut();
        let index = items
            .iter()
            .rposition(|item| matches!(item, DeferredItem::Sourced { .. }))?;
        match items.remove(index) {
            DeferredItem::Sourced { sourced, mut probe } => {
                probe.disarm();
                Some(*sourced)
            }
            _ => None,
        }
    }
}

fn board_probe_for(store: &BoardStore) -> Probe {
    #[cfg(test)]
    {
        Probe::of(crate::board_tx::board_drop_probe(store))
    }
    #[cfg(not(test))]
    {
        let _ = store;
        Probe::none()
    }
}

fn board_journal_probe_for(store: &BoardStore) -> Probe {
    #[cfg(test)]
    {
        Probe::of(crate::board_tx::board_journal_drop_probe(store))
    }
    #[cfg(not(test))]
    {
        let _ = store;
        Probe::none()
    }
}

pub(super) fn unlocked_projection(ws: &Workspace) -> Result<Projection, Error> {
    Ok(projection(ws)?)
}

pub(crate) fn with_lock_deferred<T, E: From<Error>>(
    ws: &Workspace,
    body: impl FnOnce(&WorkspaceLock<'_>, &Deferred) -> Result<T, E>,
) -> Result<T, E> {
    let deferred = Deferred::new();
    let result = {
        let lock = ws.lock().map_err(Error::from).map_err(E::from)?;
        body(&lock, &deferred)
    };
    // Drop large projections and payloads outside the store lock so waiters are not blocked on deallocation.
    drop(deferred);
    result
}

pub(crate) fn with_lock_keeping<K: Deferrable, T, E: From<Error>>(
    ws: &Workspace,
    body: impl FnOnce(&WorkspaceLock<'_>, &Deferred, &KeepSlot<'_, K>) -> Result<T, E>,
) -> (Result<T, E>, Option<Kept<K>>) {
    let deferred = Deferred::new();
    let keep = KeepSlot::new(&deferred);
    let result = match ws.lock().map_err(Error::from).map_err(E::from) {
        Ok(lock) => body(&lock, &deferred, &keep),
        Err(error) => Err(error),
    };
    // `lock` is released before extracting `kept` or dropping `deferred`.
    let kept = keep.into_kept();
    drop(deferred);
    (result, kept)
}

pub(crate) fn with_board_lock_deferred<T, E: From<Error>>(
    store: &BoardStore,
    deadline: Deadline,
    cancel: Option<&Cancel>,
    body: impl FnOnce(&mut BoardWsLock<'_>, &Deferred) -> Result<T, E>,
) -> Result<T, E> {
    let deferred = Deferred::new();
    let result = {
        let mut lock = store
            .lock_ws(deadline, cancel)
            .map_err(Error::from)
            .map_err(E::from)?;
        body(&mut lock, &deferred)
    };
    // Drop BoardProjection and BoardJournal strictly outside ws.lock.
    drop(deferred);
    result
}
