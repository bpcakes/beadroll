use super::history::Shape;
use super::world::{RUNS, World, profile};
use crate::workspace::{Failure, json_string};

pub(crate) use super::history::ROTATE_BYTES;

const MEMO: &str = "sync.git/journal-memo";

pub(crate) fn measure(
    count: usize,
    shape: Shape,
    rotate: usize,
    label: Option<&str>,
) -> Result<String, Failure> {
    let (dir, world, layout) = World::populated("sync", count, shape, rotate)?;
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
    super::remove_scratch(&dir)?;
    let label = shape.label("sync", count, label);
    let layout = layout.json_fields();
    Ok(format!(
        "{{\"label\": {}, \"shape\": {}, \"events\": {count}, \"rotate_bytes\": {rotate}, \
         {layout}, \"profile\": {}, \"runs\": {RUNS}, \"first_seconds\": {first:.4}, \"online_seconds\": {online:.4}, \
         \"seconds\": {warm:.4}, \"unprojected_seconds\": {unprojected:.4}, \
         \"cold_seconds\": {cold:.4}, ",
        json_string(&label),
        json_string(shape.name()),
        json_string(profile()),
    ))
}
