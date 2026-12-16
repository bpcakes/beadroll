use std::ffi::OsStr;
use std::time::Instant;

use beadroll_core::recap::placed_frontier;
use beadroll_core::replay::replay;

use super::history::{Shape, history};
use super::memory::{self, peak_bytes};
use super::world::profile;
use crate::workspace::{Failure, json_string};

const RUNS: usize = 7;

pub(crate) fn measure(count: usize, shape: Shape, label: Option<&str>) -> Result<String, Failure> {
    let dir = super::scratch(&format!("replay-{}-{count}", shape.name()))?;
    memory::write_files(&dir, &history(count, shape))?;
    let start = Instant::now();
    let mut parsed = memory::load(&dir)?;
    let journal_seconds = start.elapsed().as_secs_f64();
    let settled = parsed.settled_view();
    let events = settled.events().len();
    let attempted = events.saturating_sub(settled.order().values().map(Vec::len).sum());
    let (best, state) = super::fastest_of(
        RUNS,
        || parsed.clone(),
        |trial| replay(trial).map_err(|error| Failure::Failed(format!("replay failed: {error}"))),
    )?;
    let issues = state.issues().count();
    drop(state);
    let settled = parsed.settled_view();
    let (frontier, _) = super::fastest_of(
        RUNS,
        || settled,
        |journal| Ok::<_, Failure>(placed_frontier(journal)),
    )?;
    drop(parsed);
    let exe = crate::workspace::executable()?;
    let load = [OsStr::new("timing"), OsStr::new("--load"), dir.as_os_str()];
    let peak = memory::peaks(&exe, &load)?;
    let no_replay = [load[0], load[1], load[2], OsStr::new("--no-replay")];
    let journal_peak = memory::peaks(&exe, &no_replay)?;
    super::remove_scratch(&dir)?;
    let label = shape.label("replay", count, label);
    Ok(format!(
        "{{\"label\": {}, \"shape\": {}, \"events\": {events}, \"attempted\": {attempted}, \
         \"issues\": {issues}, \"profile\": {}, \"runs\": {RUNS}, \"seconds\": {best:.9}, \
         \"journal_load_seconds\": {journal_seconds:.9}, \"placed_frontier_seconds\": {frontier:.9}, \
         \"peak_bytes\": {}, \"journal_peak_bytes\": {}, \
         \"heap_peak_bytes\": {}, \"journal_heap_peak_bytes\": {}, ",
        json_string(&label),
        json_string(shape.name()),
        json_string(profile()),
        peak_bytes(peak.resident),
        peak_bytes(journal_peak.resident),
        peak_bytes(peak.heap),
        peak_bytes(journal_peak.heap),
    ))
}
