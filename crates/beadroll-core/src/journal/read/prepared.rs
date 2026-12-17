use std::sync::Arc;

use super::{Admitted, Digest, Digester, Journal, JournalOrder, nonblank_lines};

pub struct SegmentParser(Arc<Digester>);

pub struct PreparedSegment {
    bytes: Arc<Vec<u8>>,
    digester: Arc<Digester>,
    records: Vec<(Digest, Admitted)>,
}

pub struct SegmentReader<'a> {
    journal: &'a mut Journal,
    keys: Option<Arc<Digester>>,
}

impl Journal {
    pub fn segment_reader(&mut self) -> SegmentReader<'_> {
        SegmentReader {
            journal: self,
            keys: None,
        }
    }
}

impl SegmentReader<'_> {
    pub fn parser(&mut self) -> SegmentParser {
        let keys = self
            .keys
            .get_or_insert_with(|| Arc::new(self.journal.shared.digester.clone()));
        SegmentParser(Arc::clone(keys))
    }

    pub fn add_segment(&mut self, data: &[u8], replica: &str, origin: &str) {
        self.journal.add_segment(data, replica, origin);
    }
}

impl SegmentParser {
    /// Decline the entire segment if it needs the reader's error or torn-tail handling.
    pub fn parse(&self, bytes: Arc<Vec<u8>>) -> Option<PreparedSegment> {
        let mut records = Vec::new();
        for (_, line) in nonblank_lines(&bytes) {
            let (envelope, digest) = self.0.read_line(line).ok()?;
            let record = Admitted::for_replay(envelope, JournalOrder::Sequenced).ok()?;
            records.push((digest, record));
        }
        Some(PreparedSegment {
            bytes,
            digester: Arc::clone(&self.0),
            records,
        })
    }
}

impl PreparedSegment {
    pub fn install(self, reader: &mut SegmentReader<'_>, replica: &str, origin: &str) {
        if !reader
            .keys
            .as_ref()
            .is_some_and(|keys| Arc::ptr_eq(&self.digester, keys))
        {
            reader.add_segment(&self.bytes, replica, origin);
            return;
        }
        for (digest, record) in self.records {
            reader.journal.add_read(record, digest, replica, origin);
        }
    }
}
