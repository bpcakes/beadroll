use super::history::{Shape, history};
use super::world::{RUNS, World, bead, profile, write_store};
use crate::workspace::{Failure, json_string};

pub(crate) use super::history::ROTATE_BYTES;

const MEMO: &str = "sync.git/journal-memo";

pub(crate) fn measure(
    count: usize,
    shape: Shape,
    rotate: usize,
    label: Option<&str>,
) -> Result<String, Failure> {
    let bead = bead()?;
    let dir = super::scratch(&format!("sync-{}-{count}", shape.name()))?;
    let files = history(count, shape);
    let world = World::new(&dir, bead, rotate)?;
    let layout = write_store(&world.store(), &files, rotate)?;
    drop(files);
    let first = world.timed(&["sync"])?;
    let mut online = f64::INFINITY;
    for run in 0..RUNS {
        let text = format!("online {run}");
        online = online.min(world.timed(&["comments", "add", "ex-1", &text])?);
    }
    let mut best = [f64::INFINITY; 3];
    for (forgotten, best) in [&[][..], &["projection"], &["projection", MEMO]]
        .into_iter()
        .zip(&mut best)
    {
        for run in 0..RUNS {
            world.write(&format!("write {run}"))?;
            for name in forgotten {
                world.forget(name)?;
            }
            *best = best.min(world.timed(&["sync"])?);
        }
    }
    let [warm, unprojected, cold] = best;
    std::fs::remove_dir_all(&dir).map_err(|error| Failure::io("cannot remove", &dir, &error))?;
    let label = label.map_or_else(
        || format!("sync of {count} {}", shape.events()),
        str::to_owned,
    );
    Ok(format!(
        "{{\"label\": {}, \"shape\": {}, \"events\": {count}, \"rotate_bytes\": {rotate}, \
         \"segments\": {}, \"attempt_files\": {}, \"journal_bytes\": {}, \"profile\": {}, \
         \"runs\": {RUNS}, \"first_seconds\": {first:.4}, \"online_seconds\": {online:.4}, \
         \"seconds\": {warm:.4}, \"unprojected_seconds\": {unprojected:.4}, \
         \"cold_seconds\": {cold:.4}, ",
        json_string(&label),
        json_string(shape.name()),
        layout.segments,
        layout.attempts,
        layout.bytes,
        json_string(profile()),
    ))
}
