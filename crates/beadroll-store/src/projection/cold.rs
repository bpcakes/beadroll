use std::path::PathBuf;
use std::thread;

use beadroll_core::journal::JournalOrder;
use beadroll_core::replay::Group;

use super::{Held, Made, Now, Sources, TextsGeneration, kept, save};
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
    Ok(Now::Projection(Box::new(projection), sources))
}

fn prepare(groups: &[Group<'_>]) {
    let mut helpers = groups.iter().filter(|group| group.has_work());
    let Some(caller) = helpers.next() else {
        return;
    };
    thread::scope(|scope| {
        let workers: Vec<_> = helpers
            .filter_map(|job| {
                thread::Builder::new()
                    .name("bead-replay".into())
                    .stack_size(8 * 1024 * 1024)
                    .spawn_scoped(scope, || job.apply())
                    .ok()
            })
            .collect();
        caller.apply();
        for worker in workers {
            let _ = worker.join();
        }
    });
}
