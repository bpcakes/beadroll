use std::cell::RefCell;
use std::collections::HashMap;
use std::ops::{Deref, DerefMut};

use beadroll_core::id::EventId;
use beadroll_core::projection::{Projection, Record};
use beadroll_store::{Sourced, Workspace, WorkspaceLock, projection, projection_sourced};

use super::materialized::Materialized;
use super::{OwnershipAttempt, Spent};
use crate::error::Error;
use crate::link::MergeFacts;

pub(crate) struct Probe {
    #[cfg(test)]
    inner: Option<super::DropProbe>,
}

impl Probe {
    fn none() -> Self {
        Self {
            #[cfg(test)]
            inner: None,
        }
    }

    #[cfg(test)]
    fn of(probe: Option<super::DropProbe>) -> Self {
        Self { inner: probe }
    }

    fn take(&mut self) -> Self {
        Self {
            #[cfg(test)]
            inner: self.inner.take(),
        }
    }

    fn disarm(&mut self) {
        #[cfg(test)]
        if let Some(probe) = &mut self.inner {
            probe.disarm();
        }
    }
}

enum DeferredItem {
    Projection {
        _value: Box<Projection>,
    },
    Sourced {
        sourced: Box<Sourced>,
        probe: Probe,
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
    fn new() -> Self {
        Self::default()
    }

    pub(crate) fn detached() -> Self {
        Self::default()
    }

    fn push(&self, item: DeferredItem) {
        self.items.borrow_mut().push(item);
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

pub(super) fn unlocked_projection(ws: &Workspace) -> Result<Projection, Error> {
    Ok(projection(ws)?)
}

pub(crate) struct DeferredGuard<'d, T: Deferrable> {
    value: Option<T>,
    deferred: &'d Deferred,
    probe: Probe,
}

impl<'d, T: Deferrable> DeferredGuard<'d, T> {
    fn new(deferred: &'d Deferred, value: T, probe: Probe) -> Self {
        Self {
            value: Some(value),
            deferred,
            probe,
        }
    }

    pub(crate) fn as_ref(&self) -> Option<&T> {
        self.value.as_ref()
    }

    pub(super) fn into_tx_projection(
        mut self,
        convert: impl FnOnce(T) -> Projection,
    ) -> Result<Projection, Error> {
        self.probe.disarm();
        self.value
            .take()
            .map(convert)
            .ok_or_else(|| Error::Validation("deferred projection already taken".to_owned()))
    }

    pub(crate) fn release_for_replacement(mut self) -> Option<T> {
        self.probe.disarm();
        self.value.take()
    }
}

impl<T: Deferrable> Drop for DeferredGuard<'_, T> {
    fn drop(&mut self) {
        if let Some(value) = self.value.take() {
            let probe = self.probe.take();
            value.defer_into(self.deferred, probe);
        }
    }
}

pub(crate) struct DeferredOwned<'d, T: Default + Deferrable> {
    value: T,
    deferred: &'d Deferred,
}

impl<'d, T: Default + Deferrable> DeferredOwned<'d, T> {
    fn new(deferred: &'d Deferred, value: T) -> Self {
        Self { value, deferred }
    }
}

impl<T: Default + Deferrable> Deref for DeferredOwned<'_, T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        &self.value
    }
}

impl<T: Default + Deferrable> DerefMut for DeferredOwned<'_, T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.value
    }
}

impl<T: Default + Deferrable> Drop for DeferredOwned<'_, T> {
    fn drop(&mut self) {
        std::mem::take(&mut self.value).defer_into(self.deferred, Probe::none());
    }
}

pub(crate) struct HeldJournal<'d> {
    pub(crate) journal: beadroll_core::journal::Journal,
    deferred: Option<&'d Deferred>,
}

impl<'d> HeldJournal<'d> {
    pub(crate) fn new(
        journal: beadroll_core::journal::Journal,
        deferred: Option<&'d Deferred>,
    ) -> Self {
        Self { journal, deferred }
    }
}

impl Drop for HeldJournal<'_> {
    fn drop(&mut self) {
        if let Some(deferred) = self.deferred {
            deferred.defer_journal(std::mem::take(&mut self.journal));
        }
    }
}

pub(crate) struct Kept<K> {
    value: K,
    probe: Probe,
}

impl<K> Kept<K> {
    pub(crate) fn into_value(mut self) -> K {
        self.probe.disarm();
        self.value
    }
}

impl<K> Deref for Kept<K> {
    type Target = K;

    fn deref(&self) -> &Self::Target {
        &self.value
    }
}

pub(crate) struct KeepSlot<'d, K: Deferrable> {
    slot: RefCell<Option<Kept<K>>>,
    deferred: &'d Deferred,
}

impl<'d, K: Deferrable> KeepSlot<'d, K> {
    fn new(deferred: &'d Deferred) -> Self {
        Self {
            slot: RefCell::new(None),
            deferred,
        }
    }

    pub(crate) fn keep(&self, mut guard: DeferredGuard<'d, K>) {
        if let Some(value) = guard.value.take() {
            let probe = guard.probe.take();
            let replaced = self.slot.borrow_mut().replace(Kept { value, probe });
            if let Some(previous) = replaced {
                previous.value.defer_into(self.deferred, previous.probe);
            }
        }
    }

    fn into_kept(self) -> Option<Kept<K>> {
        self.slot.into_inner()
    }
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
