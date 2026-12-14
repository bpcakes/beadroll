use super::history::{ROTATE_BYTES, Shape};
use super::world::{RUNS, World, profile};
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
    let (dir, here, layout) = World::populated("merge", count, shape, ROTATE_BYTES)?;
    here.bead(&["sync"])?;
    let other = here.another(&dir.join("other"))?;
    other.bead(&["sync"])?;
    let mut best = [f64::INFINITY; 2];
    for (cold, best) in [false, true].into_iter().zip(&mut best) {
        for run in 0..RUNS {
            for n in 0..batch {
                other.write(&format!("{run}.{n}"))?;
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
    super::remove_scratch(&dir)?;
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
    let layout = layout.json_fields();
    Ok(format!(
        "{{\"label\": {}, \"shape\": {}, \"events\": {count}, \"batch\": {batch}, \
         \"concurrent\": {}, {layout}, \"profile\": {}, \"runs\": {RUNS}, \"seconds\": {warm:.4}, \
         \"cold_seconds\": {cold:.4}, ",
        json_string(&label),
        json_string(shape.name()),
        concurrent == MergeHistory::Concurrent,
        json_string(profile()),
    ))
}
