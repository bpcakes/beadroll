use std::io;
use std::path::PathBuf;
use std::sync::mpsc;
use std::thread;

use super::read_accepted;
use crate::{error::Error, fs::read_ahead, memo::FileKey, workspace::Workspace};

const CHUNK: usize = 16;
const LIMIT: u64 = 64 * 1024;
const MIN_FILES: usize = 256;
const MANY_FILES: usize = 16_384;
const MAX_READERS: usize = 8;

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

pub(super) fn visit(
    ws: &Workspace,
    paths: &[PathBuf],
    mut install: impl FnMut(&PathBuf, io::Result<Payload>) -> Result<(), Error>,
) -> Result<(), Error> {
    let count = helpers(paths.len(), ws.settings.prepare_workers);
    let mut done = 0;
    if count > 0 && !ws.settings.failpoints.has("journal.read-attempt") {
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
                    let Ok(rows) = reader.recv() else {
                        break;
                    };
                    let short = rows.len() < chunk.len();
                    for (path, row) in chunk.iter().zip(rows) {
                        result = install(path, Ok(row));
                        if result.is_err() {
                            break 'blocks;
                        }
                        done += 1;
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
            result
        })?;
    }
    for path in &paths[done..] {
        install(path, read_accepted(ws, path))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
