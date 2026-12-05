mod contend;
mod dangling;
mod decode;
mod details;
mod extend;
#[cfg(test)]
mod growth;
pub(crate) mod heap;
mod history;
mod import;
pub(crate) mod memory;
mod merge;
mod parse;
mod plan;
mod read;
mod ready;
mod renames;
mod replay;
mod sync;
mod world;

use std::ffi::OsString;
use std::fs::OpenOptions;
use std::io::Write as _;
use std::os::unix::process::ExitStatusExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, ExitStatus};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use crate::timing::memory::LoadMode;
use crate::timing::merge::MergeHistory;
use crate::workspace::{self, Failure, json_string};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Replay(usize),
    Sync(usize),
    Read(usize),
    Merge(usize),
    Contend(usize),
    Import(usize),
    Plan(usize),
    Extend(usize),
    Dangling(usize),
    Ready(usize),
    Details(usize),
    Renames(usize),
    Decode(usize),
    Parse(usize),
}

struct Measurement {
    flag: &'static str,
    count: &'static str,
    unit: &'static str,
    mode: fn(usize) -> Mode,
}

const MODES: [Measurement; 14] = [
    Measurement {
        flag: "--replay",
        count: "N",
        unit: "events",
        mode: Mode::Replay,
    },
    Measurement {
        flag: "--sync",
        count: "N",
        unit: "events",
        mode: Mode::Sync,
    },
    Measurement {
        flag: "--read",
        count: "N",
        unit: "events",
        mode: Mode::Read,
    },
    Measurement {
        flag: "--merge",
        count: "N",
        unit: "events",
        mode: Mode::Merge,
    },
    Measurement {
        flag: "--contend",
        count: "M",
        unit: "machines",
        mode: Mode::Contend,
    },
    Measurement {
        flag: "--import",
        count: "N",
        unit: "records",
        mode: Mode::Import,
    },
    Measurement {
        flag: "--plan",
        count: "N",
        unit: "records",
        mode: Mode::Plan,
    },
    Measurement {
        flag: "--extend",
        count: "N",
        unit: "issues",
        mode: Mode::Extend,
    },
    Measurement {
        flag: "--dangling",
        count: "N",
        unit: "issues",
        mode: Mode::Dangling,
    },
    Measurement {
        flag: "--ready",
        count: "N",
        unit: "issues",
        mode: Mode::Ready,
    },
    Measurement {
        flag: "--details",
        count: "N",
        unit: "issues",
        mode: Mode::Details,
    },
    Measurement {
        flag: "--renames",
        count: "N",
        unit: "copies",
        mode: Mode::Renames,
    },
    Measurement {
        flag: "--decode",
        count: "N",
        unit: "events",
        mode: Mode::Decode,
    },
    Measurement {
        flag: "--parse",
        count: "N",
        unit: "files",
        mode: Mode::Parse,
    },
];

fn modes_listed() -> Vec<String> {
    MODES
        .iter()
        .map(|named| format!("{} {}", named.flag, named.count))
        .collect()
}

fn one_mode() -> Failure {
    let mut listed = modes_listed();
    let last = listed.pop().unwrap_or_default();
    Failure::Usage(format!("one of {} and {last}", listed.join(", ")))
}

struct Options {
    label: Option<String>,
    out: Option<PathBuf>,
    command: Vec<OsString>,
    mode: Option<Mode>,
    batch: Option<usize>,
    concurrent: bool,
    writes: Option<usize>,
    latency: Option<usize>,
    rotate: Option<usize>,
    shape: history::Shape,
    load: Option<PathBuf>,
    no_replay: bool,
}

fn parse(args: Vec<OsString>) -> Result<Options, Failure> {
    let mut options = Options {
        label: None,
        out: None,
        command: Vec::new(),
        mode: None,
        batch: None,
        concurrent: false,
        writes: None,
        latency: None,
        rotate: None,
        shape: history::Shape::Plain,
        load: None,
        no_replay: false,
    };
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        let text = arg.to_string_lossy().into_owned();
        let mut value = |name: &str| {
            args.next()
                .ok_or_else(|| Failure::Usage(format!("{name} needs a value")))
        };
        if let Some(named) = MODES.iter().find(|named| named.flag == text) {
            let mode = (named.mode)(number(&value(named.flag)?, named.flag, named.unit)?);
            if options
                .mode
                .is_some_and(|set| std::mem::discriminant(&set) != std::mem::discriminant(&mode))
            {
                return Err(one_mode());
            }
            options.mode = Some(mode);
            continue;
        }
        match text.as_str() {
            "--label" => options.label = Some(value("--label")?.to_string_lossy().into_owned()),
            "--out" => options.out = Some(PathBuf::from(value("--out")?)),
            "--batch" => options.batch = Some(number(&value("--batch")?, "--batch", "events")?),
            "--concurrent" => options.concurrent = true,
            "--writes" => options.writes = Some(number(&value("--writes")?, "--writes", "writes")?),
            "--latency" => {
                options.latency = Some(number(&value("--latency")?, "--latency", "milliseconds")?);
            }
            "--rotate" => options.rotate = Some(number(&value("--rotate")?, "--rotate", "bytes")?),
            "--ownership" => options.shape = history::Shape::Ownership,
            "--churn" => options.shape = history::Shape::Churn,
            "--text" => options.shape = history::Shape::Text,
            "--load" => options.load = Some(PathBuf::from(value("--load")?)),
            "--no-replay" => options.no_replay = true,
            "--" => {
                options.command = args.collect();
                break;
            }
            _ => {
                return Err(Failure::Usage(format!(
                    "unexpected {text}; the command follows --"
                )));
            }
        }
    }
    check(&options)?;
    Ok(options)
}

fn check(options: &Options) -> Result<(), Failure> {
    let measured = options.mode.is_some();
    if options.command.is_empty() && !measured && options.load.is_none() {
        return Err(Failure::Usage(format!(
            "timing needs {}, or a command after --",
            modes_listed().join(", ")
        )));
    }
    let merge = matches!(options.mode, Some(Mode::Merge(_)));
    let contend = matches!(options.mode, Some(Mode::Contend(_)));
    let sync = matches!(options.mode, Some(Mode::Sync(_)));
    if options.concurrent && !merge {
        return Err(Failure::Usage("--concurrent goes with --merge N".into()));
    }
    if options.mode == Some(Mode::Contend(0))
        || (options.writes.is_some() || options.latency.is_some()) && !contend
    {
        return Err(Failure::Usage(
            "--writes W and --latency MS go with --contend M, of one machine or more".into(),
        ));
    }
    if options.shape != history::Shape::Plain && !measured {
        return Err(Failure::Usage(
            "--ownership, --churn and --text shape the history of a measurement".into(),
        ));
    }
    if options.batch == Some(0) || options.batch.is_some() && !merge {
        return Err(Failure::Usage(
            "--batch M, more than none, goes with --merge N".into(),
        ));
    }
    if options.rotate == Some(0) || options.rotate.is_some() && !sync {
        return Err(Failure::Usage(
            "--rotate BYTES, more than none, goes with --sync N".into(),
        ));
    }
    if options.no_replay && options.load.is_none() {
        return Err(Failure::Usage("--no-replay goes with --load DIR".into()));
    }
    Ok(())
}

pub(crate) fn main(args: Vec<OsString>) -> Result<ExitCode, Failure> {
    let options = parse(args)?;
    if let Some(dir) = &options.load {
        let mode = if options.no_replay {
            LoadMode::Journal
        } else {
            LoadMode::Replay
        };
        return memory::main(dir, mode);
    }
    let out = match options.out {
        Some(out) => out,
        None => workspace::target_dir()?.join("timing.jsonl"),
    };
    let label = options.label.as_deref();
    let started = SystemTime::now();
    let measured = match options.mode {
        Some(Mode::Replay(count)) => Some(replay::measure(count, options.shape, label)?),
        Some(Mode::Sync(count)) => {
            let rotate = options.rotate.unwrap_or(sync::ROTATE_BYTES);
            Some(sync::measure(count, options.shape, rotate, label)?)
        }
        Some(Mode::Read(count)) => Some(read::measure(count, options.shape, label)?),
        Some(Mode::Merge(count)) => {
            let batch = options.batch.unwrap_or(merge::BATCH);
            let history = if options.concurrent {
                MergeHistory::Concurrent
            } else {
                MergeHistory::Sequential
            };
            Some(merge::measure(count, options.shape, batch, history, label)?)
        }
        Some(Mode::Contend(machines)) => {
            let writes = options.writes.unwrap_or(contend::WRITES);
            let latency = options.latency.map_or(contend::LATENCY, |ms| ms as u64);
            Some(contend::measure(machines, writes, latency, label)?)
        }
        Some(Mode::Import(records)) => Some(import::measure(records, label)?),
        Some(Mode::Plan(records)) => Some(plan::measure(records, label)?),
        Some(Mode::Extend(issues)) => Some(extend::measure(issues, label)?),
        Some(Mode::Dangling(issues)) => Some(dangling::measure(issues, label)?),
        Some(Mode::Ready(issues)) => Some(ready::measure(issues, label)?),
        Some(Mode::Details(issues)) => Some(details::measure(issues, label)?),
        Some(Mode::Renames(copies)) => Some(renames::measure(copies, label)?),
        Some(Mode::Decode(count)) => Some(decode::measure(count, options.shape, label)?),
        Some(Mode::Parse(count)) => Some(parse::measure(count, options.shape, label)?),
        None => None,
    };
    if let Some(measured) = measured {
        let line = format!("{measured}{}", context(started));
        append(&out, &line)?;
        println!("timing: {line}\nrecorded in {}", out.display());
        return Ok(ExitCode::SUCCESS);
    }
    let (program, args) = options
        .command
        .split_first()
        .ok_or_else(|| Failure::Usage("timing needs a command after --".into()))?;
    let started = SystemTime::now();
    let clock = Instant::now();
    let status = Command::new(program)
        .args(args)
        .status()
        .map_err(|error| Failure::Failed(format!("cannot run {program:?}: {error}")))?;
    let seconds = clock.elapsed().as_secs_f64();
    let record = Record {
        label: options.label.as_deref(),
        command: &options.command,
        status,
        seconds,
        started,
        commit: git(&["rev-parse", "HEAD"]).map(|out| out.trim().to_owned()),
        dirty: git(&["status", "--porcelain"]).map(|out| !out.trim().is_empty()),
    };
    append(&out, &record.to_json())?;
    println!("timing: {seconds:.3} s, recorded in {}", out.display());
    Ok(if status.success() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

pub(crate) fn scratch(name: &str) -> Result<std::path::PathBuf, Failure> {
    let dir = workspace::output_dir("timing")?.join(name);
    if dir.exists() {
        std::fs::remove_dir_all(&dir)
            .map_err(|error| Failure::io("cannot remove", &dir, &error))?;
    }
    Ok(dir)
}

pub(crate) fn fastest_of<G, T, E>(
    runs: usize,
    mut given: impl FnMut() -> G,
    mut run: impl FnMut(G) -> Result<T, E>,
) -> Result<(f64, T), E> {
    let mut timed = || -> Result<(f64, T), E> {
        let input = given();
        let clock = Instant::now();
        let made = run(input)?;
        Ok((clock.elapsed().as_secs_f64(), made))
    };
    let (mut best, mut last) = timed()?;
    for _ in 1..runs {
        let (seconds, made) = timed()?;
        best = best.min(seconds);
        last = made;
    }
    Ok((best, last))
}

fn number(text: &std::ffi::OsStr, option: &str, what: &str) -> Result<usize, Failure> {
    let text = text.to_string_lossy();
    text.parse()
        .map_err(|_| Failure::Usage(format!("{option} takes a number of {what}, not {text}")))
}

fn git(args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .args(args)
        .current_dir(workspace::root())
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}

fn append(path: &Path, line: &str) -> Result<(), Failure> {
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|error| Failure::io("cannot open", path, &error))?;
    writeln!(file, "{line}").map_err(|error| Failure::io("cannot write", path, &error))
}

struct Record<'a> {
    label: Option<&'a str>,
    command: &'a [OsString],
    status: ExitStatus,
    seconds: f64,
    started: SystemTime,
    commit: Option<String>,
    dirty: Option<bool>,
}

impl Record<'_> {
    fn to_json(&self) -> String {
        let text = |value: Option<&str>| value.map_or_else(|| "null".to_owned(), json_string);
        let command: Vec<String> = self
            .command
            .iter()
            .map(|arg| json_string(&arg.to_string_lossy()))
            .collect();
        let status = match (self.status.code(), self.status.signal()) {
            (Some(code), _) => code.to_string(),
            (None, Some(signal)) => (-signal).to_string(),
            (None, None) => "null".to_owned(),
        };
        let cpus = std::thread::available_parallelism().map_or(0, usize::from);
        format!(
            "{{\"label\": {}, \"command\": [{}], \"status\": {status}, \"seconds\": {:.3}, \"started\": {}, \
             \"commit\": {}, \"dirty\": {}, \"os\": {}, \"arch\": {}, \"cpus\": {cpus}}}",
            text(self.label),
            command.join(", "),
            self.seconds,
            json_string(&utc(self.started)),
            text(self.commit.as_deref()),
            self.dirty
                .map_or("null", |dirty| if dirty { "true" } else { "false" }),
            json_string(std::env::consts::OS),
            json_string(std::env::consts::ARCH),
        )
    }
}

fn context(started: SystemTime) -> String {
    let commit = git(&["rev-parse", "HEAD"]).map(|out| out.trim().to_owned());
    let dirty = git(&["status", "--porcelain"]).map(|out| !out.trim().is_empty());
    let cpus = std::thread::available_parallelism().map_or(0, usize::from);
    format!(
        "\"started\": {}, \"commit\": {}, \"dirty\": {}, \"os\": {}, \"arch\": {}, \"cpus\": {cpus}}}",
        json_string(&utc(started)),
        commit
            .as_deref()
            .map_or_else(|| "null".to_owned(), json_string),
        dirty.map_or("null", |dirty| if dirty { "true" } else { "false" }),
        json_string(std::env::consts::OS),
        json_string(std::env::consts::ARCH),
    )
}

fn utc(time: SystemTime) -> String {
    let secs = time.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    beadroll_core::time::utc_stamp(secs)
}

#[cfg(test)]
mod tests;
