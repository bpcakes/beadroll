use std::collections::VecDeque;
use std::sync::{Arc, mpsc};
use std::thread;

use crate::fs::content_sum;
use beadroll_core::journal::{Journal, PreparedSegment, SegmentParser, SegmentReader};
use beadroll_core::projection::ContentSum;
use beadroll_git::IoError;

const WORKERS: usize = 3;
const MIN_FILES: usize = 8;
const CHECKSUM_WORKERS: usize = 4;
const MIN_CHECKSUM_FILES: usize = 16;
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

pub(super) fn delegate(count: usize, workers: usize) -> bool {
    workers >= CHECKSUM_WORKERS && count >= MIN_CHECKSUM_FILES
}

pub(super) trait Fingerprint: Send + 'static {
    const LIMIT: usize;
    fn of(bytes: &[u8]) -> Self;
}

impl Fingerprint for () {
    const LIMIT: usize = WORKERS;
    fn of(_: &[u8]) {}
}

impl Fingerprint for ContentSum {
    const LIMIT: usize = CHECKSUM_WORKERS;
    fn of(bytes: &[u8]) -> Self {
        content_sum(bytes)
    }
}

struct Worker<S> {
    input: mpsc::Sender<Arc<Vec<u8>>>,
    output: mpsc::Receiver<Option<(PreparedSegment, S)>>,
    task: thread::JoinHandle<()>,
}

impl<S: Fingerprint> Worker<S> {
    fn start(parser: SegmentParser) -> Option<Self> {
        let (input, jobs) = mpsc::channel::<Arc<Vec<u8>>>();
        let (results, output) = mpsc::channel();
        let task = thread::Builder::new()
            .name("bead-prepare".into())
            .stack_size(WORKER_STACK_BYTES)
            .spawn(move || {
                for bytes in jobs {
                    let sum = S::of(&bytes);
                    if results.send(parser.parse(bytes).map(|p| (p, sum))).is_err() {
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

    fn send<S>(&mut self, workers: &[Worker<S>], next: &mut usize) {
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

pub(super) fn read<S: Fingerprint>(
    journal: &mut Journal,
    max_workers: usize,
    files: impl ExactSizeIterator<Item = Result<Segment, IoError>>,
) -> Result<Vec<S>, IoError> {
    #[cfg(test)]
    reset_run_stats();
    let Some(mut window) = Window::<S>::new(journal, files.len(), max_workers) else {
        let mut sums = Vec::with_capacity(files.len());
        for file in files {
            let file = file?;
            sums.push(S::of(&file.bytes));
            journal.add_segment(&file.bytes, &file.replica, &file.origin);
        }
        return Ok(sums);
    };
    for file in files {
        let file = file.inspect_err(|_| window.install())?;
        window.push(file.bytes, file.replica, file.origin);
    }
    window.install();
    Ok(std::mem::take(&mut window.sums))
}

enum Pool<S> {
    Waiting,
    Active {
        workers: Vec<Worker<S>>,
        next: usize,
    },
    Serial,
}

struct Window<'a, S: Fingerprint> {
    reader: SegmentReader<'a>,
    max_workers: usize,
    pool: Pool<S>,
    sums: Vec<S>,
    pending: VecDeque<Pending>,
    #[cfg(test)]
    prepared_installs: usize,
}

impl<'a, S: Fingerprint> Window<'a, S> {
    fn new(journal: &'a mut Journal, count: usize, max_workers: usize) -> Option<Self> {
        let max_workers = max_workers.min(S::LIMIT);
        (count >= MIN_FILES && max_workers > 0).then(|| Self {
            reader: journal.segment_reader(),
            max_workers,
            pool: Pool::Waiting,
            pending: VecDeque::new(),
            sums: Vec::with_capacity(count),
            #[cfg(test)]
            prepared_installs: 0,
        })
    }

    fn start_with(&mut self, mut spawn: impl FnMut(SegmentParser) -> Option<Worker<S>>) {
        let workers: Vec<_> = (0..self.max_workers)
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
        spawn: impl FnMut(SegmentParser) -> Option<Worker<S>>,
    ) {
        if matches!(self.pool, Pool::Serial)
            || bytes.len() > MAX_BYTES
            || (bytes.len() < MIN_BYTES && self.pending.is_empty())
        {
            self.install();
            self.sums.push(S::of(&bytes));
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
                self.sums.push(S::of(&file.bytes));
                self.reader
                    .add_segment(&file.bytes, &file.replica, &file.origin);
                return;
            }
        }
        if let Pool::Active { workers, next } = &mut self.pool {
            file.send(workers, next);
        }
        self.pending.push_back(file);
        if self.pending.len() >= S::LIMIT * 2 {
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
                .filter(|(parsed, _)| parsed.is_for(&file.bytes)),
            _ => None,
        };
        if let Some((parsed, sum)) = prepared {
            self.sums.push(sum);
            #[cfg(test)]
            {
                self.prepared_installs += 1;
                record_prepared_install();
            }
            parsed.install(&mut self.reader, &file.bytes, &file.replica, &file.origin);
        } else {
            self.sums.push(S::of(&file.bytes));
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

impl<S: Fingerprint> Drop for Window<'_, S> {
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
