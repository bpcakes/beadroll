use super::history::{ROTATE_BYTES, Shape, history};
use super::world::{RUNS, World, bead, profile, write_store};
use crate::workspace::{Failure, json_string};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MergeHistory {
    Sequential,
    Concurrent,
}

pub(crate) const BATCH: usize = 10;

pub(crate) fn measure(
    count: usize,
    shape: Shape,
    batch: usize,
    concurrent: MergeHistory,
    label: Option<&str>,
) -> Result<String, Failure> {
    let bead = bead()?;
    let dir = super::scratch(&format!("merge-{}-{count}", shape.name()))?;
    let files = history(count, shape);
    let here = World::new(&dir, bead, ROTATE_BYTES)?;
    let layout = write_store(&here.store(), &files, ROTATE_BYTES)?;
    drop(files);
    here.bead(&["sync"])?;
    let other = here.another(&dir.join("other"))?;
    other.bead(&["sync"])?;
    let mut best = [f64::INFINITY; 2];
    for (cold, best) in [false, true].into_iter().zip(&mut best) {
        for run in 0..RUNS {
            for n in 0..batch {
                other.bead(&[
                    "comments",
                    "add",
                    "ex-1",
                    &format!("{run}.{n}"),
                    "--offline",
                ])?;
            }
            other.bead(&["sync"])?;
            if concurrent == MergeHistory::Concurrent {
                here.write(&format!("here {run}"))?;
            }
            if cold {
                here.forget("projection")?;
            }
            *best = best.min(here.timed(&["sync"])?);
        }
    }
    let [warm, cold] = best;
    std::fs::remove_dir_all(&dir).map_err(|error| Failure::io("cannot remove", &dir, &error))?;
    let label = label.map_or_else(
        || {
            let how = if concurrent == MergeHistory::Concurrent {
                "concurrent merges"
            } else {
                "merges"
            };
            format!("{how} of {batch} into {count} {}", shape.events())
        },
        str::to_owned,
    );
    Ok(format!(
        "{{\"label\": {}, \"shape\": {}, \"events\": {count}, \"batch\": {batch}, \
         \"concurrent\": {}, \"segments\": {}, \"attempt_files\": {}, \
         \"journal_bytes\": {}, \"profile\": {}, \"runs\": {RUNS}, \"seconds\": {warm:.4}, \
         \"cold_seconds\": {cold:.4}, ",
        json_string(&label),
        json_string(shape.name()),
        concurrent == MergeHistory::Concurrent,
        layout.segments,
        layout.attempts,
        layout.bytes,
        json_string(profile()),
    ))
}
