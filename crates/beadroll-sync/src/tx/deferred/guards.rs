use std::cell::RefCell;
use std::ops::{Deref, DerefMut};

use beadroll_core::board::{BoardJournal, BoardProjection};
use beadroll_core::projection::Projection;
use beadroll_store::Sourced;

use super::{Deferrable, Deferred};
use crate::error::Error;

#[derive(Debug)]
pub(crate) struct Probe {
    #[cfg(test)]
    inner: Option<super::super::DropProbe>,
}

impl Probe {
    pub(super) fn none() -> Self {
        Self {
            #[cfg(test)]
            inner: None,
        }
    }

    #[cfg(test)]
    pub(super) fn of(probe: Option<super::super::DropProbe>) -> Self {
        Self { inner: probe }
    }

    pub(super) fn take(&mut self) -> Self {
        Self {
            #[cfg(test)]
            inner: self.inner.take(),
        }
    }

    pub(super) fn disarm(&mut self) {
        #[cfg(test)]
        if let Some(probe) = &mut self.inner {
            probe.disarm();
        }
    }
}

#[derive(Debug)]
pub struct BoardValidated {
    projection: BoardProjection,
    #[cfg(test)]
    _probe: Probe,
}

impl BoardValidated {
    pub fn projection(&self) -> &BoardProjection {
        &self.projection
    }

    pub fn into_board_projection(self) -> BoardProjection {
        self.projection
    }
}

pub(crate) struct DeferredGuard<'d, T: Deferrable> {
    value: Option<T>,
    deferred: &'d Deferred,
    probe: Probe,
}

impl<'d, T: Deferrable> DeferredGuard<'d, T> {
    pub(super) fn new(deferred: &'d Deferred, value: T, probe: Probe) -> Self {
        Self {
            value: Some(value),
            deferred,
            probe,
        }
    }

    pub(crate) fn as_ref(&self) -> Option<&T> {
        self.value.as_ref()
    }

    pub(crate) fn into_tx_projection(
        mut self,
        convert: impl FnOnce(T) -> Projection,
    ) -> Result<Projection, Error> {
        self.probe.disarm();
        self.value
            .take()
            .map(convert)
            .ok_or_else(|| Error::Validation("deferred projection already taken".to_owned()))
    }
}

impl DeferredGuard<'_, Sourced> {
    pub(crate) fn release_for_replacement(mut self) -> Option<Sourced> {
        self.probe.disarm();
        self.value.take()
    }
}

impl DeferredGuard<'_, BoardProjection> {
    pub(crate) fn into_board_validated(mut self) -> Result<BoardValidated, Error> {
        #[cfg(test)]
        let _probe = self.probe.take();
        let projection = self.value.take().ok_or_else(|| {
            Error::Validation("deferred board projection already taken".to_owned())
        })?;
        Ok(BoardValidated {
            projection,
            #[cfg(test)]
            _probe,
        })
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
    pub(super) fn new(deferred: &'d Deferred, value: T) -> Self {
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

pub(crate) struct HeldBoardJournal<'d> {
    journal: Option<BoardJournal>,
    deferred: &'d Deferred,
    probe: Probe,
}

impl<'d> HeldBoardJournal<'d> {
    pub(super) fn new(journal: BoardJournal, deferred: &'d Deferred, probe: Probe) -> Self {
        Self {
            journal: Some(journal),
            deferred,
            probe,
        }
    }

    pub(crate) fn add_segment(
        &mut self,
        data: &[u8],
        replica: beadroll_core::id::ReplicaId,
        origin: &str,
    ) {
        if let Some(journal) = &mut self.journal {
            journal.add_segment(data, replica, origin);
        }
    }

    pub(crate) fn as_mut(&mut self) -> Option<&mut BoardJournal> {
        self.journal.as_mut()
    }

    pub(super) fn take_for_replay(mut self) -> (BoardJournal, Probe) {
        let probe = self.probe.take();
        (self.journal.take().unwrap_or_default(), probe)
    }
}

impl Drop for HeldBoardJournal<'_> {
    fn drop(&mut self) {
        if let Some(journal) = self.journal.take() {
            let probe = self.probe.take();
            self.deferred.defer_board_journal_with_probe(journal, probe);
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
    pub(super) fn new(deferred: &'d Deferred) -> Self {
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

    pub(super) fn into_kept(self) -> Option<Kept<K>> {
        self.slot.into_inner()
    }
}

pub(crate) struct DeferredAny<'d, T: Default + 'static> {
    value: T,
    deferred: &'d Deferred,
}

impl<'d, T: Default + 'static> DeferredAny<'d, T> {
    pub(super) fn new(deferred: &'d Deferred, value: T) -> Self {
        Self { value, deferred }
    }

    pub(crate) fn into_inner(mut self) -> T {
        std::mem::take(&mut self.value)
    }
}

impl<T: Default + 'static> Deref for DeferredAny<'_, T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        &self.value
    }
}

impl<T: Default + 'static> DerefMut for DeferredAny<'_, T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.value
    }
}

impl<T: Default + 'static> Drop for DeferredAny<'_, T> {
    fn drop(&mut self) {
        self.deferred.defer_any(std::mem::take(&mut self.value));
    }
}

pub(crate) struct DeferredSlot<'d, T: 'static> {
    value: Option<T>,
    deferred: &'d Deferred,
}

impl<'d, T: 'static> DeferredSlot<'d, T> {
    pub(super) fn new(deferred: &'d Deferred, value: T) -> Self {
        Self {
            value: Some(value),
            deferred,
        }
    }

    pub(crate) fn as_ref(&self) -> Option<&T> {
        self.value.as_ref()
    }

    pub(crate) fn into_inner(mut self) -> Option<T> {
        self.value.take()
    }
}

impl<T: 'static> Drop for DeferredSlot<'_, T> {
    fn drop(&mut self) {
        if let Some(value) = self.value.take() {
            self.deferred.defer_any(value);
        }
    }
}
