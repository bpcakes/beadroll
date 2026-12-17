use std::sync::Arc;

use super::{Admitted, Digest, Digester, Journal, JournalOrder, json, nonblank_lines};

pub struct SegmentParser(Arc<Digester>);

pub struct PreparedSegment {
    bytes: Arc<Vec<u8>>,
    digester: Arc<Digester>,
    records: Vec<(Digest, Admitted)>,
}

impl Journal {
    pub fn segment_parser(&mut self) -> SegmentParser {
        let keys = self
            .segment_keys
            .get_or_insert_with(|| Arc::new(self.shared.digester.clone()));
        SegmentParser(Arc::clone(keys))
    }
}

impl SegmentParser {
    /// Decline the entire segment if it needs the reader's error or torn-tail handling.
    pub fn parse(&self, bytes: Arc<Vec<u8>>) -> Option<PreparedSegment> {
        let mut records = Vec::new();
        for (_, line) in nonblank_lines(&bytes) {
            crate::work::tally(crate::work::Work::JournalLine, 1);
            let envelope = json::deserialize(line).ok()?;
            let record = Admitted::for_replay(envelope, JournalOrder::Sequenced).ok()?;
            records.push((self.0.digest(line), record));
        }
        Some(PreparedSegment {
            bytes,
            digester: Arc::clone(&self.0),
            records,
        })
    }
}

impl PreparedSegment {
    pub fn install(self, journal: &mut Journal, replica: &str, origin: &str) {
        if !journal
            .segment_keys
            .as_ref()
            .is_some_and(|keys| Arc::ptr_eq(&self.digester, keys))
        {
            journal.add_segment(&self.bytes, replica, origin);
            return;
        }
        for (digest, record) in self.records {
            journal.add_read(record, digest, replica, origin);
        }
    }
}
