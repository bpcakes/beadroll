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
use crate::fs::{EntryPresence, check_exact_entry, check_exact_leaf, dir_entries, target_exists};
use crate::layout;
use crate::workspace::Workspace;

const MAX_INSPECT_LINE_BYTES: usize = 8 * 1024 * 1024;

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

enum CandidateLine {
    Eof,
    Empty,
    NotJsonObject,
    Object,
    TooLarge,
}

fn skip_to_newline(reader: &mut BufReader<File>, path: &Path) -> Result<(), Error> {
    loop {
        let buf = reader
            .fill_buf()
            .map_err(|error| IoError::at(&error, path))?;
        if buf.is_empty() {
            return Ok(());
        }
        if let Some(pos) = buf.iter().position(|b| *b == b'\n') {
            reader.consume(pos + 1);
            return Ok(());
        }
        let len = buf.len();
        reader.consume(len);
    }
}

fn read_candidate_line(
    reader: &mut BufReader<File>,
    path: &Path,
    out: &mut Vec<u8>,
    max_bytes: usize,
) -> Result<CandidateLine, Error> {
    out.clear();
    let mut saw_any = false;
    let mut saw_non_json_ws = false;
    loop {
        let buf = reader
            .fill_buf()
            .map_err(|error| IoError::at(&error, path))?;
        if buf.is_empty() {
            return Ok(if saw_any {
                CandidateLine::Empty
            } else {
                CandidateLine::Eof
            });
        }
        let mut consumed = 0;
        let mut found_object = false;
        let mut found_other = false;
        let mut found_newline = false;
        for (idx, &byte) in buf.iter().enumerate() {
            saw_any = true;
            match byte {
                b'\n' => {
                    consumed = idx + 1;
                    found_newline = true;
                    break;
                }
                b' ' | b'\t' | b'\r' => consumed = idx + 1,
                b'\x0b' | b'\x0c' => {
                    saw_non_json_ws = true;
                    consumed = idx + 1;
                }
                b'{' if !saw_non_json_ws => {
                    consumed = idx;
                    found_object = true;
                    break;
                }
                _ => {
                    consumed = idx + 1;
                    found_other = true;
                    break;
                }
            }
        }
        reader.consume(consumed);
        if found_newline {
            return Ok(CandidateLine::Empty);
        }
        if found_other {
            skip_to_newline(reader, path)?;
            return Ok(CandidateLine::NotJsonObject);
        }
        if found_object {
            break;
        }
    }
    loop {
        let buf = reader
            .fill_buf()
            .map_err(|error| IoError::at(&error, path))?;
        if buf.is_empty() {
            return Ok(CandidateLine::Object);
        }
        if let Some(pos) = buf.iter().position(|b| *b == b'\n') {
            if max_bytes.saturating_sub(out.len()) < pos {
                return Ok(CandidateLine::TooLarge);
            }
            out.extend_from_slice(&buf[..pos]);
            reader.consume(pos + 1);
            return Ok(CandidateLine::Object);
        }
        if max_bytes.saturating_sub(out.len()) < buf.len() {
            return Ok(CandidateLine::TooLarge);
        }
        out.extend_from_slice(buf);
        let len = buf.len();
        reader.consume(len);
    }
}

#[derive(Debug, PartialEq, Eq)]
enum SegmentInspection {
    Events(usize),
    TooLarge,
}

fn inspect_segment_file(
    path: &Path,
    replica: &str,
    max_bytes: usize,
) -> Result<SegmentInspection, Error> {
    let Some(file) = open_regular_file(path)? else {
        return Ok(SegmentInspection::Events(0));
    };
    let mut reader = BufReader::new(file);
    let mut line = Vec::new();
    let mut count = 0;
    loop {
        match read_candidate_line(&mut reader, path, &mut line, max_bytes)? {
            CandidateLine::Eof => break,
            CandidateLine::Empty | CandidateLine::NotJsonObject => {}
            CandidateLine::TooLarge => return Ok(SegmentInspection::TooLarge),
            CandidateLine::Object => {
                if is_valid_segment_event_line(&line, replica) {
                    count += 1;
                }
            }
        }
    }
    Ok(SegmentInspection::Events(count))
}

#[derive(Debug, PartialEq, Eq)]
enum AttemptInspection {
    Unrelated,
    Canonical { id: String },
    MixedReplica { own_count: usize },
    TooLarge,
}

fn inspect_attempt_file(
    path: &Path,
    replica: &str,
    max_bytes: usize,
) -> Result<AttemptInspection, Error> {
    let Some(file) = open_regular_file(path)? else {
        return Ok(AttemptInspection::Unrelated);
    };
    let mut reader = BufReader::new(file);
    let mut line = Vec::new();
    let mut first_own_id = None;
    let mut own_count = 0;
    let mut saw_other_replica = false;
    loop {
        match read_candidate_line(&mut reader, path, &mut line, max_bytes)? {
            CandidateLine::Eof => break,
            CandidateLine::Empty => {}
            CandidateLine::NotJsonObject => return Ok(AttemptInspection::Unrelated),
            CandidateLine::TooLarge => return Ok(AttemptInspection::TooLarge),
            CandidateLine::Object => match classify_attempt_line(&line) {
                AttemptLine::Empty => {}
                AttemptLine::Invalid => return Ok(AttemptInspection::Unrelated),
                AttemptLine::Valid {
                    id,
                    replica: line_replica,
                } => {
                    if line_replica == replica {
                        own_count += 1;
                        if first_own_id.is_none() {
                            first_own_id = Some(id);
                        }
                    } else {
                        saw_other_replica = true;
                    }
                }
            },
        }
    }
    if own_count == 0 {
        return Ok(AttemptInspection::Unrelated);
    }
    if saw_other_replica {
        return Ok(AttemptInspection::MixedReplica { own_count });
    }
    match first_own_id {
        Some(id) => Ok(AttemptInspection::Canonical { id }),
        None => Ok(AttemptInspection::Unrelated),
    }
}

fn same_ascii_name(path: &Path, expected: &str) -> bool {
    path.file_name()
        .and_then(OsStr::to_str)
        .is_some_and(|name| name.eq_ignore_ascii_case(expected))
}

fn first_other_ci_match<'a>(
    all_entries: &'a [PathBuf],
    source: &Path,
    expected: &str,
) -> Option<&'a PathBuf> {
    all_entries
        .iter()
        .find(|entry| entry.as_path() != source && same_ascii_name(entry, expected))
}

enum SegmentRecovery {
    Fresh(PathBuf),
    CaseRename(PathBuf),
    AppendOnly(PathBuf),
    TornDestination(PathBuf),
    Ambiguous {
        conflicting: PathBuf,
        canonical: PathBuf,
    },
    ManualOrder(PathBuf),
    Manual(PathBuf),
}

fn segment_recovery_target(
    folder: &Path,
    source: &Path,
    all_entries: &[PathBuf],
    numbered: &[PathBuf],
) -> Result<SegmentRecovery, Error> {
    if let Some(lower) = source
        .file_name()
        .and_then(OsStr::to_str)
        .map(str::to_ascii_lowercase)
        .filter(|lower| is_segment_file(lower))
    {
        let canonical = folder.join(&lower);
        return Ok(match first_other_ci_match(all_entries, source, &lower) {
            None => SegmentRecovery::CaseRename(canonical),
            Some(conflicting) => SegmentRecovery::Ambiguous {
                conflicting: conflicting.clone(),
                canonical,
            },
        });
    }
    if let Some(last) = numbered.last()
        && source.file_name() < last.file_name()
    {
        return Ok(SegmentRecovery::ManualOrder(folder.to_path_buf()));
    }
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
        let occupied = first_other_ci_match(all_entries, source, &next_name).is_some()
            || same_ascii_name(source, &next_name)
            || target_exists(&destination)?;
        if !occupied {
            return Ok(SegmentRecovery::Fresh(destination));
        }
    }
    match numbered.last() {
        Some(last) => {
            if super::ends_whole(last)? {
                Ok(SegmentRecovery::AppendOnly(last.clone()))
            } else {
                Ok(SegmentRecovery::TornDestination(last.clone()))
            }
        }
        None => Ok(SegmentRecovery::Manual(folder.to_path_buf())),
    }
}

fn segment_recovery_message(path: &Path, count: usize, recovery: SegmentRecovery) -> String {
    let events_word = if count == 1 { "event" } else { "events" };
    match recovery {
        SegmentRecovery::Fresh(destination) => format!(
            "{} is not a numbered journal segment, but holds {count} journal {events_word} that \
             will not be replayed or published; append its JSONL event lines to {} (or rename it \
             to that unused path if it holds only journal events) and remove {} before running \
             bead again",
            path.display(),
            destination.display(),
            path.display(),
        ),
        SegmentRecovery::CaseRename(destination) => format!(
            "{} is not a canonical numbered journal segment, but holds {count} journal \
             {events_word} that will not be replayed or published; rename {} to {} (through a \
             temporary name on case-insensitive filesystems) and keep only its valid JSONL event \
             lines before running bead again",
            path.display(),
            path.display(),
            destination.display(),
        ),
        SegmentRecovery::AppendOnly(existing) => format!(
            "{} is not a numbered journal segment, but holds {count} journal {events_word} that \
             will not be replayed or published; append its JSONL event lines to the existing \
             segment {} (do not overwrite {}) and remove {} before running bead again",
            path.display(),
            existing.display(),
            existing.display(),
            path.display(),
        ),
        SegmentRecovery::TornDestination(existing) => format!(
            "{} is not a numbered journal segment, but holds {count} journal {events_word} that \
             will not be replayed or published; {} has an unterminated or torn final line, so \
             preserve both files until {}'s tail is repaired, then append {}'s valid JSONL event \
             lines to {} and remove {} before running bead again",
            path.display(),
            existing.display(),
            existing.display(),
            path.display(),
            existing.display(),
            path.display(),
        ),
        SegmentRecovery::Ambiguous {
            conflicting,
            canonical,
        } => format!(
            "{} is not a canonical numbered journal segment, but holds {count} journal \
             {events_word} that will not be replayed or published; {} already occupies its \
             sequence slot ({}), so preserve both files, compare and merge them in causal order \
             without overwriting {}, and remove {} only after verifying all events are in \
             numbered segments",
            path.display(),
            conflicting.display(),
            canonical.display(),
            conflicting.display(),
            path.display(),
        ),
        SegmentRecovery::ManualOrder(dir) => format!(
            "{} is not a numbered journal segment, but holds {count} journal {events_word} whose \
             filename sorts before existing numbered segments in {}; preserve it, inspect its \
             causal order relative to those segments (do not append it at the end blindly), and \
             move its events into the matching numbered segment before removing {}",
            path.display(),
            dir.display(),
            path.display(),
        ),
        SegmentRecovery::Manual(dir) => format!(
            "{} is not a numbered journal segment, but holds {count} journal {events_word} that \
             will not be replayed or published; move its JSONL event lines into an unused numbered \
             .jsonl segment in {} and remove {} before running bead again",
            path.display(),
            dir.display(),
            path.display(),
        ),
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
        let count = match inspect_segment_file(path, replica, MAX_INSPECT_LINE_BYTES)? {
            SegmentInspection::Events(0) => continue,
            SegmentInspection::Events(count) => count,
            SegmentInspection::TooLarge => {
                return Err(Error::io_message(format!(
                    "{} is not a numbered journal segment and holds a JSON object line larger \
                     than {MAX_INSPECT_LINE_BYTES} bytes, so bead cannot safely classify whether \
                     it contains journal events; inspect {} and move it out of {} (or recover any \
                     journal events into a numbered segment) before running bead again",
                    path.display(),
                    path.display(),
                    folder.display(),
                )));
            }
        };
        let recovery = segment_recovery_target(folder, path, &all_entries, &numbered)?;
        return Err(Error::io_message(segment_recovery_message(
            path, count, recovery,
        )));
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
    let id = match inspect_attempt_file(path, replica, MAX_INSPECT_LINE_BYTES)? {
        AttemptInspection::Unrelated => return Ok(()),
        AttemptInspection::TooLarge => {
            return Err(Error::io_message(format!(
                "{} is not a canonical attempt filename and holds a JSON object line larger than \
                 {MAX_INSPECT_LINE_BYTES} bytes, so bead cannot safely classify whether it \
                 contains ownership records; inspect {} and move it out of {} before running bead \
                 again",
                path.display(),
                path.display(),
                claims_dir.display(),
            )));
        }
        AttemptInspection::MixedReplica { own_count } => {
            let events_word = if own_count == 1 { "event" } else { "events" };
            return Err(Error::io_message(format!(
                "{} is not a canonical attempt filename and mixes {own_count} valid ownership \
                 {events_word} for {replica} with events from another replica; preserve {}, \
                 recover each replica's events into its own canonical claims/<event-id>.json \
                 file without overwriting existing attempts, and only then move {} out of {}",
                path.display(),
                path.display(),
                path.display(),
                claims_dir.display(),
            )));
        }
        AttemptInspection::Canonical { id } => id,
    };
    let expected_name = format!("{id}.json");
    let destination = claims_dir.join(&expected_name);
    let exact_exists = all_entries.iter().any(|entry| {
        entry.as_path() != path && entry.file_name() == Some(OsStr::new(&expected_name))
    });
    let other_ci = first_other_ci_match(all_entries, path, &expected_name);
    let message = if same_ascii_name(path, &expected_name) && other_ci.is_none() {
        format!(
            "{} is not a canonical attempt filename, but holds a valid ownership attempt that \
             will not be replayed or published; rename {} to {} (through a temporary name on \
             case-insensitive filesystems) before running bead again",
            path.display(),
            path.display(),
            destination.display(),
        )
    } else if exact_exists {
        format!(
            "{} is not a canonical attempt filename, but holds a valid ownership attempt for \
             {id} that will not be replayed or published; {} already exists, so compare both \
             files and move or remove {} out of {} only after verifying the canonical copy at {}",
            path.display(),
            destination.display(),
            path.display(),
            claims_dir.display(),
            destination.display(),
        )
    } else if let Some(conflicting) = other_ci {
        format!(
            "{} is not a canonical attempt filename, but holds a valid ownership attempt for \
             {id} that will not be replayed or published; {} conflicts with the canonical name \
             {}, so compare {} and {}, install the verified attempt at {}, and only then move or \
             remove any leftover file out of {}",
            path.display(),
            conflicting.display(),
            destination.display(),
            path.display(),
            conflicting.display(),
            destination.display(),
            claims_dir.display(),
        )
    } else if target_exists(&destination)? {
        format!(
            "{} is not a canonical attempt filename, but holds a valid ownership attempt for \
             {id} that will not be replayed or published; {} already resolves to an existing \
             entry in {}, so compare it with {}, ensure the verified attempt is stored at {}, and \
             only then move or remove {} out of {}",
            path.display(),
            destination.display(),
            claims_dir.display(),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_line_reader_skips_oversized_non_json_lines_and_caps_json_objects() {
        let dir = tempfile::tempdir().unwrap();
        let plain = dir.path().join("plain.jsonl");
        std::fs::write(&plain, "x".repeat(2048)).unwrap();
        assert_eq!(
            inspect_segment_file(&plain, "0000aa01", 64).unwrap(),
            SegmentInspection::Events(0)
        );
        assert_eq!(
            inspect_attempt_file(&plain, "0000aa01", 64).unwrap(),
            AttemptInspection::Unrelated
        );

        let huge_json = dir.path().join("huge.jsonl");
        std::fs::write(&huge_json, format!("{{\"big\":\"{}\"}}\n", "a".repeat(256))).unwrap();
        assert_eq!(
            inspect_segment_file(&huge_json, "0000aa01", 64).unwrap(),
            SegmentInspection::TooLarge
        );
        assert_eq!(
            inspect_attempt_file(&huge_json, "0000aa01", 64).unwrap(),
            AttemptInspection::TooLarge
        );
    }

    #[test]
    fn non_json_whitespace_around_records_is_rejected_as_replay_rejects_it() {
        use beadroll_test_support::events::{Event, id};

        let dir = tempfile::tempdir().unwrap();
        let ev = Event::new(&id(1), "claim")
            .replica("0000aa01")
            .data(beadroll_test_support::json!({"mode": "offline", "generation": 1}))
            .json();
        let line = crate::encode_events([&ev]).unwrap();
        for (label, wrapped) in [
            ("leading-ff", [b"\x0c".as_slice(), &line].concat()),
            ("leading-vt", [b"\x0b".as_slice(), &line].concat()),
            (
                "trailing-ff",
                [line.strip_suffix(b"\n").unwrap(), b"\x0c\n"].concat(),
            ),
            (
                "trailing-vt",
                [line.strip_suffix(b"\n").unwrap(), b"\x0b\n"].concat(),
            ),
        ] {
            let path = dir.path().join(format!("{label}.jsonl"));
            std::fs::write(&path, &wrapped).unwrap();
            assert_eq!(
                inspect_segment_file(&path, "0000aa01", 4096).unwrap(),
                SegmentInspection::Events(0),
                "{label}"
            );
            assert_eq!(
                inspect_attempt_file(&path, "0000aa01", 4096).unwrap(),
                AttemptInspection::Unrelated,
                "{label}"
            );
        }
    }
}
