use std::path::PathBuf;
use std::sync::mpsc;
use std::{io, thread};

use super::read_accepted;
use crate::{error::Error, fs::read_ahead, memo::FileKey, workspace::Workspace};

const CHUNK: usize = 16;
const LIMIT: u64 = 64 * 1024;
const MIN_FILES: usize = 128;
const MANY_FILES: usize = 16_384;
const MAX_READERS: usize = 8;
const SAMPLE: usize = 96 * CHUNK;

type Payload = (Vec<u8>, Option<FileKey>);

#[cfg(test)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct RunStats {
    pub(super) passes: usize,
    pub(super) first_workers: usize,
    pub(super) second_workers: usize,
    pub(super) spawned_workers: usize,
    pub(super) prepared_installs: usize,
}

#[cfg(test)]
thread_local! {
    static LAST_RUN: std::cell::Cell<RunStats> = const {
        std::cell::Cell::new(RunStats {
            passes: 0,
            first_workers: 0,
            second_workers: 0,
            spawned_workers: 0,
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
fn record_spawned_worker() {
    let mut stats = LAST_RUN.get();
    stats.spawned_workers += 1;
    LAST_RUN.set(stats);
}

#[cfg(test)]
fn record_pass(workers: usize) {
    let mut stats = LAST_RUN.get();
    if stats.passes == 0 {
        stats.first_workers = workers;
    } else if stats.passes == 1 {
        stats.second_workers = workers;
    }
    stats.passes += 1;
    LAST_RUN.set(stats);
}

#[cfg(test)]
fn record_prepared_install() {
    let mut stats = LAST_RUN.get();
    stats.prepared_installs += 1;
    LAST_RUN.set(stats);
}

#[derive(Clone, Copy)]
enum SpawnLimit {
    Unlimited,
    #[cfg(test)]
    AtMost(usize),
}

impl SpawnLimit {
    fn allows(self, spawned: usize) -> bool {
        let _ = spawned;
        match self {
            Self::Unlimited => true,
            #[cfg(test)]
            Self::AtMost(max) => spawned < max,
        }
    }
}

fn read(paths: &[PathBuf], send: mpsc::SyncSender<Vec<Payload>>, slot: usize, count: usize) {
    for chunk in paths.chunks(CHUNK).skip(slot).step_by(count) {
        let rows: Vec<_> = chunk
            .iter()
            .map_while(|path| read_ahead(path, LIMIT))
            .collect();
        let short = rows.len() < chunk.len();
        if send.send(rows).is_err() || short {
            return;
        }
    }
}

fn helpers(files: usize, spare: usize) -> usize {
    if files < MIN_FILES {
        0
    } else if files < MANY_FILES {
        spare.min(3)
    } else {
        spare.min(MAX_READERS)
    }
}

#[derive(Default)]
struct Progress {
    done: usize,
    waiting: u128,
    installing: u128,
}

impl Progress {
    fn observe(&mut self, start: i128, ready: i128, end: i128) {
        if start <= ready && ready <= end {
            self.waiting = self.waiting.saturating_add(ready.abs_diff(start));
            self.installing = self.installing.saturating_add(end.abs_diff(ready));
        }
    }

    fn next(self, limit: usize) -> usize {
        if self.done < SAMPLE {
            0
        } else if self.waiting > self.installing.saturating_mul(4) {
            limit
        } else {
            limit.min(3)
        }
    }
}

fn batch_with<F: FnMut() -> i128>(
    paths: &[PathBuf],
    count: usize,
    spawn_limit: SpawnLimit,
    mut clock: Option<&mut F>,
    install: &mut impl FnMut(&PathBuf, io::Result<Payload>) -> Result<(), Error>,
) -> Result<Progress, Error> {
    let mut progress = Progress::default();
    thread::scope(|scope| {
        let mut workers = Vec::with_capacity(count);
        let mut readers = Vec::with_capacity(count);
        for slot in 0..count {
            if !spawn_limit.allows(workers.len()) {
                break;
            }
            let (send, take) = mpsc::sync_channel(1);
            let Ok(task) = thread::Builder::new()
                .name("bead-claims".into())
                .spawn_scoped(scope, move || read(paths, send, slot, count))
            else {
                break;
            };
            #[cfg(test)]
            record_spawned_worker();
            workers.push(task);
            readers.push(take);
        }
        let mut result = Ok(());
        if readers.len() == count {
            #[cfg(test)]
            record_pass(count);
            'blocks: for (chunk, reader) in paths.chunks(CHUNK).zip(readers.iter().cycle()) {
                // Exclude the first two turns of the initial readers.
                let mut sample = clock
                    .as_deref_mut()
                    .filter(|_| progress.done >= 2 * count * CHUNK);
                let start = sample.as_mut().map_or(0, |now| now());
                let Ok(rows) = reader.recv() else {
                    break;
                };
                let ready = sample.as_mut().map_or(0, |now| now());
                let short = rows.len() < chunk.len();
                for (path, row) in chunk.iter().zip(rows) {
                    #[cfg(test)]
                    record_prepared_install();
                    result = install(path, Ok(row));
                    if result.is_err() {
                        break 'blocks;
                    }
                    progress.done += 1;
                }
                if let Some(now) = sample {
                    progress.observe(start, ready, now());
                }
                if short {
                    break;
                }
            }
        }
        // Cancel blocked sends before joining, even after an early error.
        drop(readers);
        for worker in workers {
            let _ = worker.join();
        }
        result.map(|()| progress)
    })
}

fn visit_with<F: FnMut() -> i128>(
    ws: &Workspace,
    mut paths: &[PathBuf],
    spawn_limit: SpawnLimit,
    mut clock: F,
    mut install: impl FnMut(&PathBuf, io::Result<Payload>) -> Result<(), Error>,
) -> Result<(), Error> {
    #[cfg(test)]
    reset_run_stats();
    let mut count = helpers(paths.len(), ws.settings.prepare_workers);
    if count > 0 && !ws.settings.failpoints.has("journal.read-attempt") {
        if count > 3
            && let Some(sample) = paths.get(..SAMPLE)
        {
            let first = batch_with(sample, 3, spawn_limit, Some(&mut clock), &mut install)?;
            paths = &paths[first.done..];
            count = first.next(count);
        }
        if count > 0 {
            let rest = batch_with(
                paths,
                count,
                spawn_limit,
                Option::<&mut F>::None,
                &mut install,
            )?;
            paths = &paths[rest.done..];
        }
    }
    for path in paths {
        install(path, read_accepted(ws, path))?;
    }
    Ok(())
}

pub(super) fn visit(
    ws: &Workspace,
    paths: &[PathBuf],
    install: impl FnMut(&PathBuf, io::Result<Payload>) -> Result<(), Error>,
) -> Result<(), Error> {
    visit_with(
        ws,
        paths,
        SpawnLimit::Unlimited,
        || ws.settings.clock.real_ns(),
        install,
    )
}

#[cfg(test)]
mod tests;
