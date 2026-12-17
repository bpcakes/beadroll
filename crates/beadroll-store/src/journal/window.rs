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
const WORKER_STACK_BYTES: usize = 4 * 1024 * 1024;

#[cfg(test)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct RunStats {
    pub(super) workers_started: usize,
    pub(super) prepared_installs: usize,
}

#[cfg(test)]
thread_local! {
    static LAST_RUN: std::cell::Cell<RunStats> = const {
        std::cell::Cell::new(RunStats {
            workers_started: 0,
            prepared_installs: 0,
        })
    };
}

#[cfg(test)]
pub(super) fn last_run_stats() -> RunStats {
    LAST_RUN.get()
}

#[cfg(test)]
fn reset_run_stats() {
    LAST_RUN.set(RunStats::default());
}

#[cfg(test)]
fn record_workers_started(count: usize) {
    let mut stats = LAST_RUN.get();
    stats.workers_started += count;
    LAST_RUN.set(stats);
}

#[cfg(test)]
fn record_prepared_install() {
    let mut stats = LAST_RUN.get();
    stats.prepared_installs += 1;
    LAST_RUN.set(stats);
}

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
            .stack_size(WORKER_STACK_BYTES)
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
        if self.slot.is_none()
            && self.eligible()
            && let Some(worker) = workers.get(*next)
        {
            if worker.input.send(Arc::clone(&self.bytes)).is_ok() {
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
    max_workers: usize,
    files: impl ExactSizeIterator<Item = Result<Segment, IoError>>,
) -> Result<(), IoError> {
    #[cfg(test)]
    reset_run_stats();
    let Some(mut window) = Window::new(journal, files.len(), max_workers) else {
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

enum Pool {
    Waiting,
    Active { workers: Vec<Worker>, next: usize },
    Serial,
}

struct Window<'a> {
    reader: SegmentReader<'a>,
    max_workers: usize,
    pool: Pool,
    pending: VecDeque<Pending>,
    #[cfg(test)]
    prepared_installs: usize,
}

impl<'a> Window<'a> {
    fn new(journal: &'a mut Journal, count: usize, max_workers: usize) -> Option<Self> {
        let max_workers = max_workers.min(WORKERS);
        (count >= MIN_FILES && max_workers > 0).then(|| Self {
            reader: journal.segment_reader(),
            max_workers,
            pool: Pool::Waiting,
            pending: VecDeque::new(),
            #[cfg(test)]
            prepared_installs: 0,
        })
    }

    fn start_with(&mut self, mut spawn: impl FnMut(SegmentParser) -> Option<Worker>) {
        let workers: Vec<Worker> = (0..self.max_workers)
            .filter_map(|_| spawn(self.reader.parser()))
            .collect();
        if workers.is_empty() {
            self.pool = Pool::Serial;
            return;
        }
        #[cfg(test)]
        record_workers_started(workers.len());
        let mut next = 0;
        for file in &mut self.pending {
            file.send(&workers, &mut next);
        }
        self.pool = Pool::Active { workers, next };
    }

    fn push(&mut self, bytes: Vec<u8>, replica: String, origin: String) {
        self.push_with(bytes, replica, origin, Worker::start);
    }

    fn push_with(
        &mut self,
        bytes: Vec<u8>,
        replica: String,
        origin: String,
        spawn: impl FnMut(SegmentParser) -> Option<Worker>,
    ) {
        if matches!(self.pool, Pool::Serial)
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
        if matches!(self.pool, Pool::Waiting)
            && file.eligible()
            && self.pending.iter().any(Pending::eligible)
        {
            self.start_with(spawn);
            if matches!(self.pool, Pool::Serial) {
                self.install();
                self.reader
                    .add_segment(&file.bytes, &file.replica, &file.origin);
                return;
            }
        }
        if let Pool::Active { workers, next } = &mut self.pool {
            file.send(workers, next);
        }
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
        let prepared = match (&self.pool, file.slot) {
            (Pool::Active { workers, .. }, Some(slot)) => workers
                .get(slot)
                .and_then(|worker| worker.output.recv().ok())
                .flatten()
                .filter(|parsed| parsed.is_for(&file.bytes)),
            _ => None,
        };
        if let Some(parsed) = prepared {
            #[cfg(test)]
            {
                self.prepared_installs += 1;
                record_prepared_install();
            }
            parsed.install(&mut self.reader, &file.bytes, &file.replica, &file.origin);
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
        let Pool::Active { workers, .. } = &mut self.pool else {
            return;
        };
        let tasks: Vec<_> = workers
            .drain(..)
            .map(|worker| {
                let Worker {
                    input,
                    output,
                    task,
                } = worker;
                drop(input);
                drop(output);
                task
            })
            .collect();
        for task in tasks {
            let _ = task.join();
        }
    }
}

#[cfg(test)]
mod tests;
