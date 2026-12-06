use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, BufRead as _, BufReader};
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};

use beadroll_core::id::is_replica_id;
use beadroll_core::journal::{AttemptLine, classify_attempt_line, is_valid_segment_event_line};
use beadroll_core::published::{is_attempt_file, is_segment_file};
use beadroll_core::text::parse_integer;
use beadroll_git::IoError;

use crate::error::Error;
use crate::fs::{EntryPresence, check_exact_entry, check_exact_leaf, dir_entries};
use crate::layout;
use crate::workspace::Workspace;

pub(super) fn has_segment_name(path: &Path) -> bool {
    path.file_name()
        .and_then(OsStr::to_str)
        .is_some_and(is_segment_file)
}

fn ends_with_ascii_ci(path: &Path, suffix: &[u8]) -> bool {
    path.file_name().is_some_and(|name| {
        let bytes = name.as_bytes();
        bytes.len() >= suffix.len()
            && bytes[bytes.len() - suffix.len()..].eq_ignore_ascii_case(suffix)
    })
}

fn open_regular_file(path: &Path) -> Result<Option<File>, Error> {
    let meta = match std::fs::metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(IoError::at(&error, path).into()),
    };
    if !meta.is_file() {
        return Ok(None);
    }
    match File::open(path) {
        Ok(file) => Ok(Some(file)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(IoError::at(&error, path).into()),
    }
}

fn count_segment_events(path: &Path, replica: &str) -> Result<usize, Error> {
    let Some(file) = open_regular_file(path)? else {
        return Ok(0);
    };
    let mut reader = BufReader::new(file);
    let mut line = Vec::new();
    let mut count = 0;
    loop {
        line.clear();
        let read = reader
            .read_until(b'\n', &mut line)
            .map_err(|error| IoError::at(&error, path))?;
        if read == 0 {
            break;
        }
        let slice = line.strip_suffix(b"\n").unwrap_or(&line);
        if is_valid_segment_event_line(slice, replica) {
            count += 1;
        }
    }
    Ok(count)
}

fn valid_attempt_id(path: &Path, replica: &str) -> Result<Option<String>, Error> {
    let Some(file) = open_regular_file(path)? else {
        return Ok(None);
    };
    let mut reader = BufReader::new(file);
    let mut line = Vec::new();
    let mut first_id = None;
    loop {
        line.clear();
        let read = reader
            .read_until(b'\n', &mut line)
            .map_err(|error| IoError::at(&error, path))?;
        if read == 0 {
            break;
        }
        let slice = line.strip_suffix(b"\n").unwrap_or(&line);
        match classify_attempt_line(slice) {
            AttemptLine::Empty => {}
            AttemptLine::Invalid => return Ok(None),
            AttemptLine::Valid {
                id,
                replica: line_replica,
            } => {
                if line_replica != replica {
                    return Ok(None);
                }
                if first_id.is_none() {
                    first_id = Some(id);
                }
            }
        }
    }
    Ok(first_id)
}

fn same_ascii_name(path: &Path, expected: &str) -> bool {
    path.file_name()
        .and_then(OsStr::to_str)
        .is_some_and(|name| name.eq_ignore_ascii_case(expected))
}

fn has_other_ci_match(all_entries: &[PathBuf], source: &Path, expected: &str) -> bool {
    all_entries
        .iter()
        .any(|entry| entry.as_path() != source && same_ascii_name(entry, expected))
}

enum SegmentRecovery {
    Fresh(PathBuf),
    CaseRename(PathBuf),
    AppendOnly(PathBuf),
    Manual(PathBuf),
}

fn segment_recovery_target(
    folder: &Path,
    source: &Path,
    all_entries: &[PathBuf],
    numbered: &[PathBuf],
) -> SegmentRecovery {
    let candidate_name = match numbered.last() {
        None => Some("000001.jsonl".to_owned()),
        Some(last) => {
            let name = last.file_name().unwrap_or_default().to_string_lossy();
            let stem = name.strip_suffix(".jsonl").unwrap_or(&name);
            parse_integer(stem)
                .and_then(|number| number.plus_one())
                .map(|next| format!("{}.jsonl", next.zero_padded(6)))
                .filter(|next| Some(OsStr::new(next.as_str())) > last.file_name())
        }
    };
    if let Some(next_name) = candidate_name {
        let destination = folder.join(&next_name);
        if same_ascii_name(source, &next_name)
            && !has_other_ci_match(all_entries, source, &next_name)
        {
            return SegmentRecovery::CaseRename(destination);
        }
        let occupied = has_other_ci_match(all_entries, source, &next_name)
            || same_ascii_name(source, &next_name)
            || std::fs::symlink_metadata(&destination).is_ok();
        if !occupied {
            return SegmentRecovery::Fresh(destination);
        }
    }
    match numbered.last() {
        Some(last) => SegmentRecovery::AppendOnly(last.clone()),
        None => SegmentRecovery::Manual(folder.to_path_buf()),
    }
}

pub(super) fn replica_segments(folder: &Path, replica: &str) -> Result<Vec<PathBuf>, Error> {
    let all_entries = dir_entries(folder)?;
    let mut numbered = Vec::new();
    let mut excluded = Vec::new();
    for path in &all_entries {
        if has_segment_name(path) {
            numbered.push(path.clone());
        } else if ends_with_ascii_ci(path, b".jsonl") {
            excluded.push(path);
        }
    }
    for path in excluded {
        let count = count_segment_events(path, replica)?;
        if count > 0 {
            let events_word = if count == 1 { "event" } else { "events" };
            let message = match segment_recovery_target(folder, path, &all_entries, &numbered) {
                SegmentRecovery::Fresh(destination) => format!(
                    "{} is not a numbered journal segment, but holds {count} journal \
                     {events_word} that will not be replayed or published; append its JSONL event \
                     lines to {} (or rename it to that unused path if it holds only journal \
                     events) and remove {} before running bead again",
                    path.display(),
                    destination.display(),
                    path.display(),
                ),
                SegmentRecovery::CaseRename(destination) => format!(
                    "{} is not a canonical numbered journal segment, but holds {count} journal \
                     {events_word} that will not be replayed or published; rename {} to {} \
                     (through a temporary name on case-insensitive filesystems) and keep only its \
                     valid JSONL event lines before running bead again",
                    path.display(),
                    path.display(),
                    destination.display(),
                ),
                SegmentRecovery::AppendOnly(existing) => format!(
                    "{} is not a numbered journal segment, but holds {count} journal \
                     {events_word} that will not be replayed or published; append its JSONL event \
                     lines to the existing segment {} (do not overwrite {}) and remove {} before \
                     running bead again",
                    path.display(),
                    existing.display(),
                    existing.display(),
                    path.display(),
                ),
                SegmentRecovery::Manual(dir) => format!(
                    "{} is not a numbered journal segment, but holds {count} journal \
                     {events_word} that will not be replayed or published; move its JSONL event \
                     lines into an unused numbered .jsonl segment in {} and remove {} before \
                     running bead again",
                    path.display(),
                    dir.display(),
                    path.display(),
                ),
            };
            return Err(Error::io_message(message));
        }
    }
    Ok(numbered)
}

pub(crate) fn check_excluded_attempt(
    claims_dir: &Path,
    replica: &str,
    path: &Path,
    all_entries: &[PathBuf],
) -> Result<(), Error> {
    if !ends_with_ascii_ci(path, b".json") {
        return Ok(());
    }
    let Some(id) = valid_attempt_id(path, replica)? else {
        return Ok(());
    };
    let expected_name = format!("{id}.json");
    let destination = claims_dir.join(&expected_name);
    let message = if same_ascii_name(path, &expected_name)
        && !has_other_ci_match(all_entries, path, &expected_name)
    {
        format!(
            "{} is not a canonical attempt filename, but holds a valid ownership attempt that \
             will not be replayed or published; rename {} to {} (through a temporary name on \
             case-insensitive filesystems) before running bead again",
            path.display(),
            path.display(),
            destination.display(),
        )
    } else if has_other_ci_match(all_entries, path, &expected_name)
        || same_ascii_name(path, &expected_name)
        || std::fs::symlink_metadata(&destination).is_ok()
    {
        format!(
            "{} is not a canonical attempt filename, but holds a valid ownership attempt for \
             {id} that will not be replayed or published; {} already exists, so compare both \
             files and move or remove {} out of {} before running bead again",
            path.display(),
            destination.display(),
            path.display(),
            claims_dir.display(),
        )
    } else {
        format!(
            "{} is not a canonical attempt filename, but holds a valid ownership attempt that \
             will not be replayed or published; rename {} to {} before running bead again",
            path.display(),
            path.display(),
            destination.display(),
        )
    };
    Err(Error::io_message(message))
}

pub(super) fn validated_replica_folder(ws: &Workspace, replica: &str) -> Result<PathBuf, Error> {
    if !is_replica_id(replica) {
        return Err(Error::Identity(format!(
            "replica id {replica:?} is not eight lowercase hex digits"
        )));
    }
    let _ = check_exact_entry(&ws.events_dir, replica)?;
    Ok(ws.events_dir.join(replica))
}

pub fn check_attempt_target(ws: &Workspace, path: &Path) -> Result<(), Error> {
    let Ok(rel) = path.strip_prefix(&ws.events_dir) else {
        return Ok(());
    };
    let components: Vec<&str> = rel
        .iter()
        .map(OsStr::to_str)
        .collect::<Option<Vec<_>>>()
        .ok_or_else(|| {
            Error::Validation(format!(
                "{} is not a canonical attempt path",
                path.display()
            ))
        })?;
    let [machine, claims, file] = components.as_slice() else {
        return Err(Error::Validation(format!(
            "{} is not a canonical attempt path",
            path.display()
        )));
    };
    if !is_replica_id(machine) {
        return Err(Error::Identity(format!(
            "replica id {machine:?} is not eight lowercase hex digits"
        )));
    }
    if *claims != layout::CLAIMS || !is_attempt_file(file) {
        return Err(Error::Validation(format!(
            "{} is not a canonical attempt path",
            path.display()
        )));
    }
    if check_exact_entry(&ws.events_dir, machine)? == EntryPresence::Absent {
        return Ok(());
    }
    let machine_dir = ws.events_dir.join(machine);
    if check_exact_entry(&machine_dir, claims)? == EntryPresence::Absent {
        return Ok(());
    }
    let claims_dir = machine_dir.join(claims);
    if ws.holding() && ws.claims.borrow().has_exact_file(&claims_dir, path) {
        return Ok(());
    }
    let _ = check_exact_leaf(&claims_dir, file)?;
    Ok(())
}
