use std::ffi::OsString;
use std::path::Path;
use std::process::{Command, ExitCode, Output, Stdio};
use std::time::Instant;

use beadroll_core::journal::Journal;
use beadroll_core::replay::replay;

use super::heap;
use super::history::{Files, ROTATE_BYTES, segments};
use crate::workspace::Failure;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LoadMode {
    Journal,
    Replay,
}

#[derive(Default)]
pub(super) struct Layout {
    pub(super) segments: usize,
    pub(super) attempts: usize,
    pub(super) bytes: usize,
}

impl Layout {
    pub(super) fn json_fields(&self) -> String {
        format!(
            "\"segments\": {}, \"attempt_files\": {}, \"journal_bytes\": {}",
            self.segments, self.attempts, self.bytes
        )
    }
}

pub(super) fn write_journal(
    events: &Path,
    files: &[Files],
    rotate: usize,
) -> Result<Layout, Failure> {
    let mut layout = Layout::default();
    let write = |path: &Path, data: &[u8]| {
        std::fs::write(path, data).map_err(|error| Failure::io("cannot write", path, &error))?;
        Ok::<usize, Failure>(data.len())
    };
    for machine in files {
        let folder = events.join(&machine.replica);
        let claims = folder.join("claims");
        std::fs::create_dir_all(&claims)
            .map_err(|error| Failure::io("cannot create", &claims, &error))?;
        let segments = segments(&machine.segment, rotate);
        for (n, data) in segments.iter().enumerate() {
            let path = folder.join(format!("{:06}.jsonl", n + 1));
            layout.bytes += write(&path, data)?;
        }
        layout.segments += segments.len();
        for (name, data) in &machine.attempts {
            let path = claims.join(name);
            layout.bytes += write(&path, data)?;
        }
        layout.attempts += machine.attempts.len();
    }
    Ok(layout)
}

pub(crate) fn write_files(dir: &Path, files: &[Files]) -> Result<(), Failure> {
    write_journal(dir, files, ROTATE_BYTES).map(drop)
}

pub(crate) fn load(dir: &Path) -> Result<Journal, Failure> {
    let mut journal = Journal::new();
    let machines = sorted(dir)?;
    for machine in &machines {
        let replica = machine.file_name().unwrap_or_default().to_string_lossy();
        for path in sorted(machine)? {
            if path.extension().is_some_and(|ext| ext == "jsonl") {
                let data = std::fs::read(&path)
                    .map_err(|error| Failure::io("cannot read", &path, &error))?;
                let origin = path.display().to_string();
                journal.add_segment(&data, &replica, &origin);
            }
        }
    }
    for machine in &machines {
        let replica = machine.file_name().unwrap_or_default().to_string_lossy();
        let claims = machine.join("claims");
        for path in sorted(&claims)? {
            let data =
                std::fs::read(&path).map_err(|error| Failure::io("cannot read", &path, &error))?;
            let origin = path.display().to_string();
            journal.add_attempt(&data, &replica, &origin);
        }
    }
    journal.settle();
    Ok(journal)
}

fn sorted(dir: &Path) -> Result<Vec<std::path::PathBuf>, Failure> {
    let listing = match std::fs::read_dir(dir) {
        Ok(listing) => listing,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(Failure::io("cannot list", dir, &error)),
    };
    let mut paths = Vec::new();
    for entry in listing {
        paths.push(
            entry
                .map_err(|error| Failure::io("cannot list", dir, &error))?
                .path(),
        );
    }
    paths.sort();
    Ok(paths)
}

pub(crate) fn main(dir: &Path, replaying: LoadMode) -> Result<ExitCode, Failure> {
    let mut journal = load(dir)?;
    let events = journal.settled_view().events().len();
    if replaying == LoadMode::Replay {
        let state =
            replay(journal).map_err(|error| Failure::Failed(format!("replay failed: {error}")))?;
        println!("{events} events, {} issues", state.issues().count());
    } else {
        println!("{events} events");
    }
    println!("{HEAP_PEAK} {}", heap::peak());
    Ok(ExitCode::SUCCESS)
}

pub(crate) fn bead(args: Vec<OsString>) -> ExitCode {
    let code = beadroll::run_with(args);
    eprintln!("{HEAP_PEAK} {}", heap::peak());
    eprintln!("{HEAP_HELD} {}", heap::held());
    code
}

pub(super) const HEAP_PEAK: &str = "heap peak:";

const HEAP_HELD: &str = "heap held:";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Peaks {
    pub(crate) resident: Option<u64>,
    pub(crate) heap: Option<u64>,
}

pub(super) struct Timed {
    pub(super) output: Output,
    pub(super) seconds: f64,
    pub(super) resident: Option<u64>,
}

pub(super) fn timed(program: &Path, configure: impl Fn(&mut Command)) -> std::io::Result<Timed> {
    let flag = if cfg!(target_os = "macos") {
        "-l"
    } else {
        "-v"
    };
    let run = |command: &mut Command| {
        configure(command);
        command.stdin(Stdio::null()).output()
    };
    let clock = Instant::now();
    let (output, measured) = match run(Command::new("/usr/bin/time").arg(flag).arg(program)) {
        Ok(output) => (output, true),
        Err(_) => (run(&mut Command::new(program))?, false),
    };
    let seconds = clock.elapsed().as_secs_f64();
    let resident = measured
        .then(|| peak_of(&String::from_utf8_lossy(&output.stderr)))
        .flatten();
    Ok(Timed {
        output,
        seconds,
        resident,
    })
}

pub(crate) fn peaks(program: &Path, args: &[&std::ffi::OsStr]) -> Result<Peaks, Failure> {
    let timed = timed(program, |command| {
        command.args(args);
    })
    .map_err(|error| Failure::io("cannot run", program, &error))?;
    if !timed.output.status.success() {
        return Err(Failure::Failed(format!(
            "{} failed: {}",
            program.display(),
            String::from_utf8_lossy(&timed.output.stderr).trim()
        )));
    }
    Ok(Peaks {
        resident: timed.resident,
        heap: heap_of(&String::from_utf8_lossy(&timed.output.stdout)),
    })
}

pub(super) fn peak_bytes(peak: Option<u64>) -> String {
    peak.map_or_else(|| "null".to_owned(), |peak| peak.to_string())
}

pub(super) fn heap_of(said: &str) -> Option<u64> {
    said.lines()
        .find_map(|line| line.strip_prefix(HEAP_PEAK)?.trim().parse().ok())
}

pub(super) fn peak_of(report: &str) -> Option<u64> {
    report.lines().find_map(|line| {
        let line = line.trim();
        if let Some(bytes) = line.strip_suffix("maximum resident set size") {
            return bytes.trim().parse().ok();
        }
        let kilobytes = line.strip_prefix("Maximum resident set size (kbytes):")?;
        kilobytes.trim().parse::<u64>().ok().map(|k| k * 1024)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::timing::history::{Shape, attempt_events, history};

    #[test]
    fn both_reports_are_read() {
        let macos = "        0.01 real         0.00 user         0.00 sys\n\
                     \x20            1490944  maximum resident set size\n\
                     \x20                  0  average shared memory size\n";
        assert_eq!(peak_of(macos), Some(1_490_944));
        let gnu = "\tCommand being timed: \"true\"\n\tMaximum resident set size (kbytes): 1876\n";
        assert_eq!(peak_of(gnu), Some(1876 * 1024));
        assert_eq!(peak_of("sh: /usr/bin/time: not found"), None);
        assert_eq!(heap_of("200 events\nheap peak: 4096\n"), Some(4096));
        assert_eq!(heap_of("200 events\n"), None);
    }

    #[test]
    fn a_history_written_to_disk_loads_as_it_was_generated() {
        let dir = tempfile::tempdir().unwrap();
        let files = history(500, Shape::Ownership);
        write_files(dir.path(), &files).unwrap();
        let loaded = load(dir.path()).unwrap();
        assert_eq!(loaded.settled().unwrap().events().len(), 500);
        assert!(loaded.settled().unwrap().invalid().is_empty());
        let sequenced: usize = loaded
            .settled()
            .unwrap()
            .order()
            .values()
            .map(Vec::len)
            .sum();
        let attempted = attempt_events(&files);
        assert_eq!(sequenced + attempted, 500);
        assert!(attempted > 0);
    }
}
