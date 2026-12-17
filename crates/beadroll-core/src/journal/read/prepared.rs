use std::sync::Arc;

use super::{Admitted, Digest, Digester, Journal, JournalOrder, PreparedRecord, nonblank_lines};

pub struct SegmentParser(Arc<Digester>);

pub struct PreparedSegment {
    bytes: Arc<Vec<u8>>,
    digester: Arc<Digester>,
    records: Vec<(Digest, PreparedRecord)>,
}

pub struct SegmentReader<'a> {
    journal: &'a mut Journal,
    digester: Option<Arc<Digester>>,
}

impl Journal {
    pub fn segment_reader(&mut self) -> SegmentReader<'_> {
        SegmentReader {
            journal: self,
            digester: None,
        }
    }
}

impl SegmentReader<'_> {
    pub fn parser(&mut self) -> SegmentParser {
        let digester = self
            .digester
            .get_or_insert_with(|| Arc::new(self.journal.shared.digester.clone()));
        SegmentParser(Arc::clone(digester))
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
            let record = Admitted::for_replay(envelope, JournalOrder::Sequenced)
                .ok()?
                .into_prepared();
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
    pub fn is_for(&self, bytes: &Arc<Vec<u8>>) -> bool {
        Arc::ptr_eq(&self.bytes, bytes)
    }

    pub fn install(
        self,
        reader: &mut SegmentReader<'_>,
        expected: &Arc<Vec<u8>>,
        replica: &str,
        origin: &str,
    ) {
        if !self.is_for(expected)
            || !reader
                .digester
                .as_ref()
                .is_some_and(|digester| Arc::ptr_eq(&self.digester, digester))
        {
            reader.add_segment(expected, replica, origin);
            return;
        }
        for (digest, record) in self.records {
            reader.journal.add_prepared(record, digest, replica, origin);
        }
    }
}
