use std::collections::VecDeque;
use std::sync::{Arc, mpsc};
use std::thread;

use beadroll_core::journal::{Journal, PreparedSegment, SegmentParser, SegmentReader};
use beadroll_git::IoError;

const WORKERS: usize = 3;
const MIN_FILES: usize = 8;
const WINDOW: usize = WORKERS * 2;
const MIN_BYTES: usize = 32 * 1024;
const MAX_BYTES: usize = 512 * 1024;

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
    slot: Option<usize>,
    bytes: Arc<Vec<u8>>,
    replica: String,
    origin: String,
}

impl Pending {
    fn eligible(&self) -> bool {
        self.bytes.len() >= MIN_BYTES
    }

    fn send(&mut self, workers: &[Worker], next: &mut usize) {
        if self.eligible()
            && let Some(worker) = workers.get(*next)
        {
            if worker.input.send(self.bytes.clone()).is_ok() {
                self.slot = Some(*next);
            }
            *next = (*next + 1) % workers.len();
        }
    }
}

pub(super) struct Segment {
    pub(super) bytes: Vec<u8>,
    pub(super) replica: String,
    pub(super) origin: String,
}

pub(super) fn read(
    journal: &mut Journal,
    files: impl ExactSizeIterator<Item = Result<Segment, IoError>>,
) -> Result<(), IoError> {
    let Some(mut window) = Window::new(journal, files.len()) else {
        for file in files {
            let file = file?;
            journal.add_segment(&file.bytes, &file.replica, &file.origin);
        }
        return Ok(());
    };
    for file in files {
        let file = file.inspect_err(|_| window.install())?;
        window.push(file.bytes, file.replica, file.origin);
    }
    window.install();
    Ok(())
}

struct Window<'a> {
    reader: SegmentReader<'a>,
    enabled: bool,
    workers: Vec<Worker>,
    next: usize,
    pending: VecDeque<Pending>,
}

impl<'a> Window<'a> {
    fn new(journal: &'a mut Journal, count: usize) -> Option<Self> {
        (count >= MIN_FILES).then(|| Self {
            reader: journal.segment_reader(),
            enabled: true,
            workers: Vec::new(),
            next: 0,
            pending: VecDeque::new(),
        })
    }

    fn start(&mut self) {
        let count =
            thread::available_parallelism().map_or(0, |n| n.get().saturating_sub(1).min(WORKERS));
        self.workers = (0..count)
            .filter_map(|_| Worker::start(self.reader.parser()))
            .collect();
        self.enabled = !self.workers.is_empty();
        for file in &mut self.pending {
            file.send(&self.workers, &mut self.next);
        }
    }

    fn push(&mut self, bytes: Vec<u8>, replica: String, origin: String) {
        if !self.enabled
            || bytes.len() > MAX_BYTES
            || (bytes.len() < MIN_BYTES && self.pending.is_empty())
        {
            self.install();
            self.reader.add_segment(&bytes, &replica, &origin);
            return;
        }
        let mut file = Pending {
            slot: None,
            bytes: Arc::new(bytes),
            replica,
            origin,
        };
        // One eligible file alone cannot overlap another parse.
        if self.workers.is_empty() && file.eligible() && self.pending.iter().any(Pending::eligible)
        {
            self.start();
        }
        file.send(&self.workers, &mut self.next);
        self.pending.push_back(file);
        if self.pending.len() >= WINDOW {
            self.install_first();
        }
    }

    fn install_first(&mut self) {
        let Some(file) = self.pending.pop_front() else {
            return;
        };
        // Replies on each worker follow submission order.
        if let Some(slot) = file.slot
            && let Ok(Some(parsed)) = self.workers[slot].output.recv()
        {
            parsed.install(&mut self.reader, &file.replica, &file.origin);
        } else {
            self.reader
                .add_segment(&file.bytes, &file.replica, &file.origin);
        }
    }

    fn install(&mut self) {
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
            enabled: true,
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
            assert!(window.pending.len() < WINDOW);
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
    fn isolated_eligible_files_start_no_workers() {
        let mut journal = Journal::new();
        let mut window = Window::new(&mut journal, MIN_FILES).unwrap();
        for n in 0..2 * WINDOW {
            let size = if n % WINDOW == 0 { MIN_BYTES } else { 12 };
            window.push(vec![b' '; size], "a".into(), "empty".into());
            assert!(window.workers.is_empty());
            assert!(window.pending.len() < WINDOW);
        }
        window.install();
        assert!(window.pending.is_empty());
    }

    #[test]
    fn short_histories_and_unusual_segment_sizes_start_no_workers() {
        let mut journal = Journal::new();
        assert!(Window::new(&mut journal, MIN_FILES - 1).is_none());
        for bytes in [32 * 1024 - 1, 512 * 1024 + 1] {
            let mut window = Window::new(&mut journal, MIN_FILES).unwrap();
            window.push(vec![b' '; bytes], "a".into(), "empty".into());
            assert!(window.workers.is_empty());
            assert!(window.pending.is_empty());
        }
    }
}
