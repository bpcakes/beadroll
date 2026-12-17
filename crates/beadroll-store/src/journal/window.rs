use std::collections::VecDeque;
use std::sync::{Arc, mpsc};
use std::thread;

use beadroll_core::journal::{Journal, PreparedSegment, SegmentParser, SegmentReader};

const WORKERS: usize = 3;
const MIN_FILES: usize = 8;

struct Worker {
    input: mpsc::Sender<Arc<Vec<u8>>>,
    output: mpsc::Receiver<Option<PreparedSegment>>,
    task: thread::JoinHandle<()>,
}

impl Worker {
    fn start(parser: SegmentParser) -> Option<Self> {
        let (input, jobs) = mpsc::channel();
        let (results, output) = mpsc::channel();
        let task = thread::Builder::new()
            .name("bead-prepare".into())
            .spawn(move || {
                for bytes in jobs {
                    if results.send(parser.parse(bytes)).is_err() {
                        break;
                    }
                }
            })
            .ok()?;
        Some(Self {
            input,
            output,
            task,
        })
    }
}

struct Pending {
    slot: usize,
    bytes: Arc<Vec<u8>>,
    replica: String,
    origin: String,
}

pub(super) struct Window<'a> {
    reader: SegmentReader<'a>,
    limit: usize,
    workers: Vec<Worker>,
    next: usize,
    pending: VecDeque<Pending>,
}

impl<'a> Window<'a> {
    pub(super) fn new(journal: &'a mut Journal, count: usize) -> Self {
        let limit = if count < MIN_FILES {
            0
        } else {
            thread::available_parallelism().map_or(0, |n| n.get().saturating_sub(1).min(WORKERS))
        };
        Self {
            reader: journal.segment_reader(),
            limit,
            workers: Vec::new(),
            next: 0,
            pending: VecDeque::new(),
        }
    }

    pub(super) fn push(&mut self, bytes: Vec<u8>, replica: String, origin: String) {
        if self.limit > 0 && (32 * 1024..=512 * 1024).contains(&bytes.len()) {
            if self.workers.is_empty() {
                self.workers = (0..self.limit)
                    .filter_map(|_| Worker::start(self.reader.parser()))
                    .collect();
                self.limit = self.workers.len();
            }
            if let Some(worker) = self.workers.get(self.next) {
                let bytes = Arc::new(bytes);
                // Each worker replies in order. A disconnect leaves the original bytes queued.
                let _ = worker.input.send(bytes.clone());
                self.pending.push_back(Pending {
                    slot: self.next,
                    bytes,
                    replica,
                    origin,
                });
                self.next = (self.next + 1) % self.limit;
                if self.pending.len() >= 2 * self.limit {
                    self.install_first();
                }
                return;
            }
        }
        self.install();
        self.reader.add_segment(&bytes, &replica, &origin);
    }

    fn install_first(&mut self) {
        let Some(file) = self.pending.pop_front() else {
            return;
        };
        let worker = &self.workers[file.slot];
        if let Ok(Some(parsed)) = worker.output.recv() {
            parsed.install(&mut self.reader, &file.replica, &file.origin);
        } else {
            self.reader
                .add_segment(&file.bytes, &file.replica, &file.origin);
        }
    }

    pub(super) fn install(&mut self) {
        while !self.pending.is_empty() {
            self.install_first();
        }
    }
}

impl Drop for Window<'_> {
    fn drop(&mut self) {
        for worker in self.workers.drain(..) {
            drop(worker.input);
            let _ = worker.task.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use beadroll_test_support::events::{Event, ordered_id};

    #[test]
    fn disconnected_workers_replay_the_original_bytes_in_input_order() {
        let mut actual = Journal::new();
        let mut expected = actual.clone();
        let (input, jobs) = mpsc::channel();
        let (results, output) = mpsc::channel();
        drop(jobs);
        drop(results);
        let stopped = Worker {
            input,
            output,
            task: thread::spawn(|| ()),
        };
        let mut reader = actual.segment_reader();
        let active = Worker::start(reader.parser()).unwrap();
        let mut window = Window {
            reader,
            limit: 2,
            workers: vec![stopped, active],
            next: 0,
            pending: VecDeque::new(),
        };
        for i in 0..11 {
            let origin = format!("segment {i}");
            let event = Event::new(&ordered_id(i), "init").json();
            let mut data = crate::journal::encode_events([event]).unwrap();
            data.resize(32 * 1024, b' ');
            expected.add_segment(&data, "a", &origin);
            window.push(data, "a".into(), origin);
            assert!(window.pending.len() < 4);
        }
        window.install();
        drop(window);
        let a = actual.settled_view();
        let b = expected.settled_view();
        assert!(a.records().eq(b.records()));
        assert!(a.order().iter().eq(b.order().iter()));
        assert_eq!(a.invalid(), b.invalid());
    }

    #[test]
    fn short_histories_and_unusual_segment_sizes_start_no_workers() {
        let mut journal = Journal::new();
        for (files, bytes) in [
            (MIN_FILES - 1, 256 * 1024),
            (MIN_FILES, 32 * 1024 - 1),
            (MIN_FILES, 512 * 1024 + 1),
        ] {
            let mut window = Window::new(&mut journal, files);
            window.push(vec![b' '; bytes], "a".into(), "empty".into());
            assert!(window.workers.is_empty());
            assert!(window.pending.is_empty());
        }
    }
}
