pub(crate) mod history;

use std::ffi::OsStr;
use std::path::Path;
use std::process::ExitCode;

use beadroll_core::board::BoardProjection;

use super::heap;
use super::memory::{self, peak_bytes};
use super::world::profile;
use crate::workspace::{Failure, json_string};

const RUNS: usize = 7;
const SNAPSHOT_FILE: &str = "board-snapshot.brbd";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BoardLoadMode {
    ColdReplay,
    JournalOnly,
    Snapshot,
}

pub(crate) fn load_main(dir: &Path, mode: BoardLoadMode) -> Result<ExitCode, Failure> {
    match mode {
        BoardLoadMode::JournalOnly => {
            let journal = history::load_journal(&dir.join("events"))?;
            println!("loaded board journal (empty={})", journal.is_empty());
        }
        BoardLoadMode::ColdReplay => {
            let journal = history::load_journal(&dir.join("events"))?;
            let projection = journal.replay();
            println!(
                "{} events, {} threads, {} messages",
                projection.ancestry().len(),
                projection.threads().len(),
                projection.messages().len(),
            );
        }
        BoardLoadMode::Snapshot => {
            let path = dir.join(SNAPSHOT_FILE);
            let bytes =
                std::fs::read(&path).map_err(|error| Failure::io("cannot read", &path, &error))?;
            let projection = BoardProjection::decode(&bytes).map_err(|error| {
                Failure::Failed(format!("board projection decode failed: {error}"))
            })?;
            println!(
                "{} events, {} threads, {} messages",
                projection.ancestry().len(),
                projection.threads().len(),
                projection.messages().len(),
            );
        }
    }
    println!("{} {}", memory::HEAP_PEAK, heap::peak());
    Ok(ExitCode::SUCCESS)
}

struct InProcessMetrics {
    events: usize,
    threads: usize,
    messages: usize,
    snapshot_bytes: usize,
    parse_seconds: f64,
    replay_seconds: f64,
    cold_seconds: f64,
    encode_seconds: f64,
    snapshot_decode_seconds: f64,
    snapshot_load_seconds: f64,
    snapshot_heap_bytes: usize,
}

fn measure_in_process(dir: &Path) -> Result<InProcessMetrics, Failure> {
    let events_dir = dir.join("events");
    let (parse_seconds, journal) =
        super::fastest_of(RUNS, || (), |()| history::load_journal(&events_dir))?;
    let (replay_seconds, projection) = super::fastest_of(
        RUNS,
        || (),
        |()| Ok::<BoardProjection, Failure>(journal.replay()),
    )?;
    let (cold_seconds, _) = super::fastest_of(
        RUNS,
        || (),
        |()| history::load_journal(&events_dir).map(|j| j.replay()),
    )?;
    let events = projection.ancestry().len();
    let threads = projection.threads().len();
    let messages = projection.messages().len();

    let (encode_seconds, encoded) = super::fastest_of(
        RUNS,
        || (),
        |()| Ok::<Vec<u8>, Failure>(projection.encode()),
    )?;
    let snapshot_bytes = encoded.len();
    let snap_path = dir.join(SNAPSHOT_FILE);
    std::fs::write(&snap_path, &encoded)
        .map_err(|error| Failure::io("cannot write", &snap_path, &error))?;

    let decode_err = |error| Failure::Failed(format!("board projection decode failed: {error}"));
    let (snapshot_decode_seconds, _) = super::fastest_of(
        RUNS,
        || (),
        |()| BoardProjection::decode(&encoded).map_err(decode_err),
    )?;
    let (snapshot_load_seconds, _) = super::fastest_of(
        RUNS,
        || (),
        |()| {
            let bytes = std::fs::read(&snap_path)
                .map_err(|error| Failure::io("cannot read", &snap_path, &error))?;
            BoardProjection::decode(&bytes).map_err(decode_err)
        },
    )?;

    drop(projection);
    drop(journal);
    let before = heap::held();
    let held_proj = BoardProjection::decode(&encoded).map_err(decode_err)?;
    let snapshot_heap_bytes = heap::held().saturating_sub(before);
    drop(held_proj);

    Ok(InProcessMetrics {
        events,
        threads,
        messages,
        snapshot_bytes,
        parse_seconds,
        replay_seconds,
        cold_seconds,
        encode_seconds,
        snapshot_decode_seconds,
        snapshot_load_seconds,
        snapshot_heap_bytes,
    })
}

pub(crate) fn measure(count: usize, label: Option<&str>) -> Result<String, Failure> {
    let dir = super::scratch(&format!("board-{count}"))?;
    let files = history::generate(count)?;
    let layout = history::write_files(&dir.join("events"), &files)?;
    drop(files);

    let in_proc = measure_in_process(&dir)?;

    let exe = crate::workspace::executable()?;
    let cold_args = [
        OsStr::new("timing"),
        OsStr::new("--load-board"),
        dir.as_os_str(),
    ];
    let cold_peak = memory::peaks(&exe, &cold_args)?;
    let journal_args = [
        cold_args[0],
        cold_args[1],
        cold_args[2],
        OsStr::new("--no-replay"),
    ];
    let journal_peak = memory::peaks(&exe, &journal_args)?;
    let snap_args = [
        cold_args[0],
        cold_args[1],
        cold_args[2],
        OsStr::new("--snapshot"),
    ];
    let snapshot_peak = memory::peaks(&exe, &snap_args)?;
    super::remove_scratch(&dir)?;

    let label = label.map_or_else(|| format!("board-{count}"), str::to_owned);
    Ok(format!(
        "{{\"label\": {}, \"events\": {}, \"threads\": {}, \"messages\": {}, \
         \"replicas\": {}, \"segments\": {}, \"journal_bytes\": {}, \"snapshot_bytes\": {}, \
         \"profile\": {}, \"runs\": {RUNS}, \"parse_seconds\": {:.4}, \
         \"replay_seconds\": {:.4}, \"cold_seconds\": {:.4}, \"encode_seconds\": {:.4}, \
         \"snapshot_decode_seconds\": {:.4}, \"snapshot_load_seconds\": {:.4}, \
         \"snapshot_heap_bytes\": {}, \"cold_peak_bytes\": {}, \"cold_heap_peak_bytes\": {}, \
         \"journal_peak_bytes\": {}, \"journal_heap_peak_bytes\": {}, \
         \"snapshot_peak_bytes\": {}, \"snapshot_heap_peak_bytes\": {}, ",
        json_string(&label),
        in_proc.events,
        in_proc.threads,
        in_proc.messages,
        layout.replicas,
        layout.segments,
        layout.bytes,
        in_proc.snapshot_bytes,
        json_string(profile()),
        in_proc.parse_seconds,
        in_proc.replay_seconds,
        in_proc.cold_seconds,
        in_proc.encode_seconds,
        in_proc.snapshot_decode_seconds,
        in_proc.snapshot_load_seconds,
        in_proc.snapshot_heap_bytes,
        peak_bytes(cold_peak.resident),
        peak_bytes(cold_peak.heap),
        peak_bytes(journal_peak.resident),
        peak_bytes(journal_peak.heap),
        peak_bytes(snapshot_peak.resident),
        peak_bytes(snapshot_peak.heap),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_board_history_replays_cleanly_and_measures_in_process() {
        let dir = tempfile::tempdir().unwrap();
        let files = history::generate(200).unwrap();
        let layout = history::write_files(&dir.path().join("events"), &files).unwrap();
        assert_eq!(layout.replicas, 4);
        assert!(layout.segments >= 4);
        assert!(layout.bytes > 0);

        let journal = history::load_journal(&dir.path().join("events")).unwrap();
        let proj = journal.replay();
        assert_eq!(proj.ancestry().len(), 200);
        assert!(proj.pending().is_empty());
        assert!(proj.chain_breaks().is_empty());
        assert!(proj.diagnostics().is_empty());
        assert!(!proj.threads().is_empty());
        assert!(!proj.messages().is_empty());
        assert_eq!(BoardProjection::decode(&proj.encode()).unwrap(), proj);

        let metrics = measure_in_process(dir.path()).unwrap();
        assert_eq!(metrics.events, 200);
        assert_eq!(metrics.threads, proj.threads().len());
        assert_eq!(metrics.messages, proj.messages().len());
        assert!(metrics.snapshot_bytes > 0);

        for mode in [
            BoardLoadMode::JournalOnly,
            BoardLoadMode::ColdReplay,
            BoardLoadMode::Snapshot,
        ] {
            assert_eq!(load_main(dir.path(), mode).unwrap(), ExitCode::SUCCESS);
        }
    }

    #[test]
    fn zero_event_board_history_and_missing_load_dir_are_handled() {
        let dir = tempfile::tempdir().unwrap();
        let files = history::generate(0).unwrap();
        let layout = history::write_files(&dir.path().join("events"), &files).unwrap();
        assert_eq!(layout.replicas, 0);
        assert_eq!(layout.segments, 0);
        assert_eq!(layout.bytes, 0);

        let metrics = measure_in_process(dir.path()).unwrap();
        assert_eq!(metrics.events, 0);
        assert_eq!(metrics.threads, 0);
        assert_eq!(metrics.messages, 0);
        for mode in [
            BoardLoadMode::JournalOnly,
            BoardLoadMode::ColdReplay,
            BoardLoadMode::Snapshot,
        ] {
            assert_eq!(load_main(dir.path(), mode).unwrap(), ExitCode::SUCCESS);
        }

        let missing = dir.path().join("does-not-exist");
        for mode in [
            BoardLoadMode::JournalOnly,
            BoardLoadMode::ColdReplay,
            BoardLoadMode::Snapshot,
        ] {
            assert!(load_main(&missing, mode).is_err(), "{mode:?} should fail");
        }
    }
}
