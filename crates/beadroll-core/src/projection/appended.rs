use crate::id::EventId;
use crate::journal::{Event, Journal, JournalOrder};
use crate::json::Value;
use crate::op::Op;
use crate::state::Target;

use super::Projection;

#[derive(Clone, Debug)]
pub struct Record {
    pub value: Value,
    pub replica: String,
    pub origin: String,
    pub sequenced: bool,
}

impl Record {
    fn order(&self) -> JournalOrder {
        if self.sequenced {
            JournalOrder::Sequenced
        } else {
            JournalOrder::Attempt
        }
    }
}

#[derive(Clone, Debug)]
pub struct Appended {
    readable: Option<ReadableAppended>,
}

#[derive(Clone, Debug)]
pub(super) struct ReadableAppended(Journal);

impl ReadableAppended {
    pub(super) fn records(&self) -> &[Event] {
        self.0.raw()
    }

    pub(super) fn into_journal(self) -> Journal {
        self.0
    }

    pub(super) fn about(&self, projection: &Projection) -> Vec<EventId> {
        let mut about = Vec::new();
        for event in self.records() {
            about.extend(event.issue().and_then(Target::id));
            if let Op::Create(making) = event.op()
                && !projection.state.by_key.contains_key(&making.key)
            {
                about.extend(projection.state.awaiting.waiting(&making.key));
            }
        }
        about
    }
}

impl Default for Appended {
    fn default() -> Self {
        Self {
            readable: Some(ReadableAppended(Journal::new())),
        }
    }
}

impl Appended {
    pub(crate) fn is_empty(&self) -> bool {
        self.readable()
            .is_some_and(|batch| batch.records().is_empty())
    }

    pub(super) fn readable(&self) -> Option<&ReadableAppended> {
        self.readable.as_ref()
    }

    pub(super) fn into_readable(self) -> Option<ReadableAppended> {
        self.readable
    }

    fn read(&mut self, add: impl FnOnce(&mut Journal) -> bool) {
        if let Some(batch) = &mut self.readable
            && !add(&mut batch.0)
        {
            self.readable = None;
        }
    }

    pub fn new() -> Appended {
        Appended::default()
    }

    pub fn add_segment(&mut self, data: &[u8], replica: &str, origin: &str) {
        self.read(|journal| journal.try_add_segment(data, replica, origin));
    }

    pub fn add_attempt(&mut self, data: &[u8], replica: &str, origin: &str) {
        self.read(|journal| journal.try_add_attempt(data, replica, origin).is_ok());
    }

    pub fn add(&mut self, record: Record) {
        if !self.is_readable() {
            record.value.discard();
            return;
        }
        self.read(|journal| {
            let order = record.order();
            journal.try_add_record(record.value, &record.replica, &record.origin, order)
        });
    }

    pub fn is_readable(&self) -> bool {
        self.readable.is_some()
    }

    /// ```compile_fail,E0308
    /// use beadroll_core::projection::{Appended, Record};
    /// fn collect_lazy(records: impl Iterator<Item = Record>) {
    ///     Appended::read_records(records);
    /// }
    /// ```
    pub fn read_records(records: &mut (impl Iterator<Item = Record> + ?Sized)) -> Self {
        let mut batch = Self::new();
        for record in records {
            batch.add(record);
            if !batch.is_readable() {
                break;
            }
        }
        batch
    }
}

pub struct OwnedRecords(std::vec::IntoIter<Record>);

impl OwnedRecords {
    pub fn read_batch(&mut self) -> Appended {
        Appended::read_records(&mut self.0)
    }

    pub fn remaining(&self) -> &[Record] {
        self.0.as_slice()
    }
}

impl From<Vec<Record>> for OwnedRecords {
    fn from(records: Vec<Record>) -> Self {
        Self(records.into_iter())
    }
}

impl Drop for OwnedRecords {
    fn drop(&mut self) {
        for record in &mut self.0 {
            record.value.discard();
        }
    }
}

impl From<OwnedRecords> for Appended {
    fn from(mut records: OwnedRecords) -> Self {
        records.read_batch()
    }
}

impl From<Vec<Record>> for Appended {
    fn from(records: Vec<Record>) -> Appended {
        OwnedRecords::from(records).into()
    }
}

#[cfg(test)]
pub(crate) fn journal_of(records: impl IntoIterator<Item = Record>) -> Journal {
    let mut journal = Journal::new();
    for record in records {
        let order = record.order();
        journal.add(record.value, &record.replica, &record.origin, order);
    }
    journal
}
