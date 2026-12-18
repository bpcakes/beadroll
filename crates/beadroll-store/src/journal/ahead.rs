use std::path::PathBuf;
use std::sync::mpsc;
use std::{io, thread};

use super::read_accepted;
use crate::{Clock, error::Error, fs::read_ahead, memo::FileKey, workspace::Workspace};

const CHUNK: usize = 16;
const LIMIT: u64 = 64 * 1024;
const MIN_FILES: usize = 128;
const MANY_FILES: usize = 16_384;
const MAX_READERS: usize = 8;
const SAMPLE: usize = 96 * CHUNK;

type Payload = (Vec<u8>, Option<FileKey>);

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

fn batch(
    paths: &[PathBuf],
    count: usize,
    clock: Option<&Clock>,
    install: &mut impl FnMut(&PathBuf, io::Result<Payload>) -> Result<(), Error>,
) -> Result<Progress, Error> {
    let mut progress = Progress::default();
    thread::scope(|scope| {
        let mut workers = Vec::with_capacity(count);
        let mut readers = Vec::with_capacity(count);
        for slot in 0..count {
            let (send, take) = mpsc::sync_channel(1);
            let Ok(task) = thread::Builder::new()
                .name("bead-claims".into())
                .spawn_scoped(scope, move || read(paths, send, slot, count))
            else {
                break;
            };
            workers.push(task);
            readers.push(take);
        }
        let mut result = Ok(());
        if readers.len() == count {
            'blocks: for (chunk, reader) in paths.chunks(CHUNK).zip(readers.iter().cycle()) {
                // Exclude the first two turns of the initial readers.
                let sample = clock.filter(|_| progress.done >= 2 * count * CHUNK);
                let start = sample.map_or(0, Clock::real_ns);
                let Ok(rows) = reader.recv() else {
                    break;
                };
                let ready = sample.map_or(0, Clock::real_ns);
                let short = rows.len() < chunk.len();
                for (path, row) in chunk.iter().zip(rows) {
                    result = install(path, Ok(row));
                    if result.is_err() {
                        break 'blocks;
                    }
                    progress.done += 1;
                }
                if let Some(clock) = sample {
                    progress.observe(start, ready, clock.real_ns());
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

pub(super) fn visit(
    ws: &Workspace,
    mut paths: &[PathBuf],
    mut install: impl FnMut(&PathBuf, io::Result<Payload>) -> Result<(), Error>,
) -> Result<(), Error> {
    let mut count = helpers(paths.len(), ws.settings.prepare_workers);
    if count > 0 && !ws.settings.failpoints.has("journal.read-attempt") {
        if count > 3
            && let Some(sample) = paths.get(..SAMPLE)
        {
            let first = batch(sample, 3, Some(&ws.settings.clock), &mut install)?;
            paths = &paths[first.done..];
            count = first.next(count);
        }
        if count > 0 {
            let rest = batch(paths, count, None, &mut install)?;
            paths = &paths[rest.done..];
        }
    }
    for path in paths {
        install(path, read_accepted(ws, path))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
