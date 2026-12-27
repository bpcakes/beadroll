use std::path::PathBuf;
use std::thread;

use beadroll_core::journal::JournalOrder;
use beadroll_core::replay::Group;

use super::{Held, Made, Now, Sourced, Sources, TextsGeneration, kept, save};
use crate::journal::{ContentSums, load_listed};
use crate::view::ViewError;
use crate::workspace::Workspace;

pub(super) fn rebuild(ws: &Workspace, segments: &[PathBuf], build: &str) -> Result<Now, ViewError> {
    let loaded = load_listed(ws, segments, ContentSums::Compute)?;
    let sources = Sources::read(ws, segments, &loaded);
    let mut projection = beadroll_core::projection::project_with(
        loaded.journal,
        ws.settings.prepare_workers,
        prepare,
    )?;
    let read = (segments.iter().zip(loaded.segments))
        .map(|(path, (key, sum))| kept(ws, path, key, JournalOrder::Sequenced, sum))
        .chain(loaded.attempts.iter().map(|attempt| {
            kept(
                ws,
                &attempt.path,
                attempt.key,
                JournalOrder::Attempt,
                attempt.sum,
            )
        }))
        .collect::<Option<Vec<Held>>>();
    if let Some(files) = read.filter(|_| loaded.whole) {
        let build = build.to_owned();
        let texts = TextsGeneration::ZERO;
        save(
            ws,
            Made {
                build,
                files,
                texts,
            },
            &mut projection,
        );
    }
    Ok(Now::Projection(Box::new(Sourced::new(
        projection,
        sources,
        loaded.attempt_error,
    ))))
}

const WORKER_STACK_BYTES: usize = 8 * 1024 * 1024;

#[cfg(test)]
thread_local! {
    static LAST_WORKERS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn reset_workers() {
    LAST_WORKERS.set(0);
}

#[cfg(test)]
fn record_workers(count: usize) {
    LAST_WORKERS.set(LAST_WORKERS.get() + count);
}

#[cfg(test)]
fn last_workers() -> usize {
    LAST_WORKERS.get()
}

fn prepare(groups: &[Group<'_>]) {
    prepare_up_to(groups, usize::MAX);
}

fn prepare_up_to(groups: &[Group<'_>], max_spawns: usize) {
    let mut helpers = groups.iter().filter(|group| group.has_work());
    let Some(caller) = helpers.next() else {
        return;
    };
    thread::scope(|scope| {
        let mut workers = Vec::new();
        let mut local = Vec::new();
        for job in helpers {
            let spawned = (workers.len() < max_spawns)
                .then(|| {
                    thread::Builder::new()
                        .name("bead-replay".into())
                        .stack_size(WORKER_STACK_BYTES)
                        .spawn_scoped(scope, || job.apply())
                        .ok()
                })
                .flatten();
            match spawned {
                Some(worker) => workers.push(worker),
                None => local.push(job),
            }
        }
        #[cfg(test)]
        record_workers(workers.len());
        caller.apply();
        for job in local {
            job.apply();
        }
        for worker in workers {
            let _ = worker.join();
        }
    });
}

#[cfg(test)]
mod tests;
