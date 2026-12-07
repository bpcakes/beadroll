use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use beadroll_core::published::is_segment_file;
use beadroll_core::text::parse_integer;

use crate::error::Error;
use crate::fs::target_exists;

use super::inspect::{MAX_INSPECT_LINE_BYTES, SourceKind};

pub(super) fn same_ascii_name(path: &Path, expected: &str) -> bool {
    path.file_name()
        .and_then(OsStr::to_str)
        .is_some_and(|name| name.eq_ignore_ascii_case(expected))
}

pub(super) fn first_other_ci_match<'a>(
    all_entries: &'a [PathBuf],
    source: &Path,
    expected: &str,
) -> Option<&'a PathBuf> {
    all_entries
        .iter()
        .find(|entry| entry.as_path() != source && same_ascii_name(entry, expected))
}

pub(super) enum SegmentRecovery {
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

pub(super) fn segment_recovery_target(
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
            if crate::journal::ends_whole(last)? {
                Ok(SegmentRecovery::AppendOnly(last.clone()))
            } else {
                Ok(SegmentRecovery::TornDestination(last.clone()))
            }
        }
        None => Ok(SegmentRecovery::Manual(folder.to_path_buf())),
    }
}

pub(super) fn segment_too_large_message(path: &Path, folder: &Path, kind: SourceKind) -> String {
    match kind {
        SourceKind::RegularFile => format!(
            "{} is not a numbered journal segment and holds a JSON object line larger than \
             {MAX_INSPECT_LINE_BYTES} bytes, so bead cannot safely classify whether it contains \
             journal events; inspect {} and move it out of {} (or recover any journal events into \
             a numbered segment) before running bead again",
            path.display(),
            path.display(),
            folder.display(),
        ),
        SourceKind::Symlink => format!(
            "{} is a symlink rather than a numbered journal segment, and its target holds a JSON \
             object line larger than {MAX_INSPECT_LINE_BYTES} bytes, so bead cannot safely \
             classify whether it contains journal events; inspect its target, copy any verified \
             journal events into a new private (0600) regular numbered segment without modifying \
             the target, and remove the symlink {} from {} before running bead again",
            path.display(),
            path.display(),
            folder.display(),
        ),
    }
}

pub(super) fn segment_recovery_message(
    path: &Path,
    count: usize,
    kind: SourceKind,
    recovery: SegmentRecovery,
) -> String {
    let events_word = if count == 1 { "event" } else { "events" };
    match kind {
        SourceKind::RegularFile => regular_segment_message(path, count, events_word, recovery),
        SourceKind::Symlink => symlink_segment_message(path, count, events_word, recovery),
    }
}

fn regular_segment_message(
    path: &Path,
    count: usize,
    events_word: &str,
    recovery: SegmentRecovery,
) -> String {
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
             sequence slot ({}), so preserve both files, compare them against the published tip \
             without editing or prepending before any already-published bytes in {} (changing a \
             published prefix causes JOURNAL_FORK), place any unpublished events into an unused \
             ordered numbered segment where possible, and remove {} only after verifying all \
             events are intact",
            path.display(),
            conflicting.display(),
            canonical.display(),
            conflicting.display(),
            path.display(),
        ),
        SegmentRecovery::ManualOrder(dir) => format!(
            "{} is not a numbered journal segment, but holds {count} journal {events_word} whose \
             filename sorts before existing numbered segments in {}; preserve it, compare it \
             against the published tip and inspect its causal order (do not append it at the end \
             blindly and do not edit or prepend before any already-published bytes in existing \
             segments, which causes JOURNAL_FORK), place recovered events into an unused ordered \
             numbered segment where possible, and remove {} only after verifying all events are \
             intact",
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

fn symlink_segment_message(
    path: &Path,
    count: usize,
    events_word: &str,
    recovery: SegmentRecovery,
) -> String {
    match recovery {
        SegmentRecovery::Fresh(destination) => format!(
            "{} is a symlink rather than a numbered journal segment, and its target holds {count} \
             journal {events_word} that will not be replayed or published; copy its verified JSONL \
             event lines into a new private (0600) regular file at {} (do not reuse the symlink \
             or modify its target) and remove the symlink {} before running bead again",
            path.display(),
            destination.display(),
            path.display(),
        ),
        SegmentRecovery::CaseRename(destination) => format!(
            "{} is a symlink rather than a canonical numbered journal segment, and its target \
             holds {count} journal {events_word} that will not be replayed or published; copy its \
             verified JSONL event lines into a new private (0600) regular file and replace the \
             symlink with it at {} (moving the symlink aside first on case-insensitive \
             filesystems; do not reuse the symlink or modify its target) before running bead again",
            path.display(),
            destination.display(),
        ),
        SegmentRecovery::AppendOnly(existing) => format!(
            "{} is a symlink rather than a numbered journal segment, and its target holds {count} \
             journal {events_word} that will not be replayed or published; copy its verified JSONL \
             event lines onto the end of existing segment {} (do not overwrite {} or modify the \
             symlink target) and remove the symlink {} before running bead again",
            path.display(),
            existing.display(),
            existing.display(),
            path.display(),
        ),
        SegmentRecovery::TornDestination(existing) => format!(
            "{} is a symlink rather than a numbered journal segment, and its target holds {count} \
             journal {events_word} that will not be replayed or published; {} has an unterminated \
             or torn final line, so preserve both the symlink target and {} until {}'s tail is \
             repaired, then copy {}'s verified JSONL event lines onto the end of {} without \
             modifying the symlink target and remove the symlink {} before running bead again",
            path.display(),
            existing.display(),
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
            "{} is a symlink rather than a canonical numbered journal segment, and its target \
             holds {count} journal {events_word} that will not be replayed or published; {} \
             already occupies its sequence slot ({}), so preserve both the symlink target and {}, \
             compare them against the published tip without editing or prepending before any \
             already-published bytes in {} (changing a published prefix causes JOURNAL_FORK), copy \
             any unpublished events into a new private (0600) regular file at an unused ordered \
             numbered segment where possible without reusing the symlink or modifying its target, \
             and remove the symlink {} only after verifying all events are intact",
            path.display(),
            conflicting.display(),
            canonical.display(),
            conflicting.display(),
            conflicting.display(),
            path.display(),
        ),
        SegmentRecovery::ManualOrder(dir) => format!(
            "{} is a symlink rather than a numbered journal segment, and its target holds {count} \
             journal {events_word} whose filename sorts before existing numbered segments in {}; \
             preserve its target, compare it against the published tip and inspect its causal \
             order (do not append it at the end blindly and do not edit or prepend before any \
             already-published bytes in existing segments, which causes JOURNAL_FORK), copy \
             recovered events into a new private (0600) regular file at an unused ordered numbered \
             segment where possible without reusing the symlink or modifying its target, and \
             remove the symlink {} only after verifying all events are intact",
            path.display(),
            dir.display(),
            path.display(),
        ),
        SegmentRecovery::Manual(dir) => format!(
            "{} is a symlink rather than a numbered journal segment, and its target holds {count} \
             journal {events_word} that will not be replayed or published; copy its verified JSONL \
             event lines into a new private (0600) regular file at an unused numbered .jsonl \
             segment in {} (do not reuse the symlink or modify its target) and remove the symlink \
             {} before running bead again",
            path.display(),
            dir.display(),
            path.display(),
        ),
    }
}

pub(super) fn attempt_too_large_message(
    path: &Path,
    claims_dir: &Path,
    kind: SourceKind,
) -> String {
    match kind {
        SourceKind::RegularFile => format!(
            "{} is not a canonical attempt filename and holds a JSON object line larger than \
             {MAX_INSPECT_LINE_BYTES} bytes, so bead cannot safely classify whether it contains \
             ownership records; inspect {} and move it out of {} before running bead again",
            path.display(),
            path.display(),
            claims_dir.display(),
        ),
        SourceKind::Symlink => format!(
            "{} is a symlink rather than a canonical attempt filename, and its target holds a \
             JSON object line larger than {MAX_INSPECT_LINE_BYTES} bytes, so bead cannot safely \
             classify whether it contains ownership records; inspect its target without modifying \
             it and remove the symlink {} from {} before running bead again",
            path.display(),
            path.display(),
            claims_dir.display(),
        ),
    }
}

pub(super) fn mixed_replica_attempt_message(
    path: &Path,
    claims_dir: &Path,
    replica: &str,
    own_count: usize,
    kind: SourceKind,
) -> String {
    let events_word = if own_count == 1 { "event" } else { "events" };
    match kind {
        SourceKind::RegularFile => format!(
            "{} is not a canonical attempt filename and mixes {own_count} valid ownership \
             {events_word} for {replica} with events from another replica; preserve {}, do not \
             move records into another replica's claims directory based on their replica field, \
             restore only whole verified attempts from a trusted journal or published commit into \
             their canonical claims/<event-id>.json path without overwriting existing attempts, \
             and only then move {} out of {}",
            path.display(),
            path.display(),
            path.display(),
            claims_dir.display(),
        ),
        SourceKind::Symlink => format!(
            "{} is a symlink rather than a canonical attempt filename, and its target mixes \
             {own_count} valid ownership {events_word} for {replica} with events from another \
             replica; preserve the symlink target, do not move records into another replica's \
             claims directory based on their replica field, restore only whole verified attempts \
             from a trusted journal or published commit as new private (0600) regular files at \
             their canonical claims/<event-id>.json path without overwriting existing attempts or \
             modifying the symlink target, and only then remove the symlink {} from {}",
            path.display(),
            path.display(),
            claims_dir.display(),
        ),
    }
}

pub(super) enum AttemptDestination {
    CaseOnly,
    ExactExists,
    CaseConflict(PathBuf),
    Aliased,
    Fresh,
}

pub(super) fn classify_attempt_destination(
    claims_dir: &Path,
    path: &Path,
    all_entries: &[PathBuf],
    expected_name: &str,
) -> Result<(PathBuf, AttemptDestination), Error> {
    let destination = claims_dir.join(expected_name);
    let exact_exists = all_entries.iter().any(|entry| {
        entry.as_path() != path && entry.file_name() == Some(OsStr::new(expected_name))
    });
    let other_ci = first_other_ci_match(all_entries, path, expected_name);
    let dest = if same_ascii_name(path, expected_name) && other_ci.is_none() {
        AttemptDestination::CaseOnly
    } else if exact_exists {
        AttemptDestination::ExactExists
    } else if let Some(conflicting) = other_ci {
        AttemptDestination::CaseConflict(conflicting.clone())
    } else if target_exists(&destination)? {
        AttemptDestination::Aliased
    } else {
        AttemptDestination::Fresh
    };
    Ok((destination, dest))
}

pub(super) fn canonical_attempt_message(
    path: &Path,
    claims_dir: &Path,
    id: &str,
    destination: &Path,
    kind: SourceKind,
    target: AttemptDestination,
) -> String {
    match kind {
        SourceKind::RegularFile => {
            regular_attempt_message(path, claims_dir, id, destination, target)
        }
        SourceKind::Symlink => symlink_attempt_message(path, claims_dir, id, destination, target),
    }
}

fn regular_attempt_message(
    path: &Path,
    claims_dir: &Path,
    id: &str,
    destination: &Path,
    target: AttemptDestination,
) -> String {
    match target {
        AttemptDestination::CaseOnly => format!(
            "{} is not a canonical attempt filename, but holds a valid ownership attempt that \
             will not be replayed or published; rename {} to {} (through a temporary name on \
             case-insensitive filesystems) before running bead again",
            path.display(),
            path.display(),
            destination.display(),
        ),
        AttemptDestination::ExactExists => format!(
            "{} is not a canonical attempt filename, but holds a valid ownership attempt for {id} \
             that will not be replayed or published; {} already exists, so compare both files and \
             move or remove {} out of {} only after verifying the canonical copy at {}",
            path.display(),
            destination.display(),
            path.display(),
            claims_dir.display(),
            destination.display(),
        ),
        AttemptDestination::CaseConflict(conflicting) => format!(
            "{} is not a canonical attempt filename, but holds a valid ownership attempt for {id} \
             that will not be replayed or published; {} conflicts with the canonical name {}, so \
             compare {} and {}, install the verified attempt at {}, and only then move or remove \
             any leftover file out of {}",
            path.display(),
            conflicting.display(),
            destination.display(),
            path.display(),
            conflicting.display(),
            destination.display(),
            claims_dir.display(),
        ),
        AttemptDestination::Aliased => format!(
            "{} is not a canonical attempt filename, but holds a valid ownership attempt for {id} \
             that will not be replayed or published; {} already resolves to an existing entry in \
             {}, so compare it with {}, ensure the verified attempt is stored at {}, and only \
             then move or remove {} out of {}",
            path.display(),
            destination.display(),
            claims_dir.display(),
            path.display(),
            destination.display(),
            path.display(),
            claims_dir.display(),
        ),
        AttemptDestination::Fresh => format!(
            "{} is not a canonical attempt filename, but holds a valid ownership attempt that \
             will not be replayed or published; rename {} to {} before running bead again",
            path.display(),
            path.display(),
            destination.display(),
        ),
    }
}

fn symlink_attempt_message(
    path: &Path,
    claims_dir: &Path,
    id: &str,
    destination: &Path,
    target: AttemptDestination,
) -> String {
    match target {
        AttemptDestination::CaseOnly => format!(
            "{} is a symlink rather than a canonical attempt filename, and its target holds a \
             valid ownership attempt that will not be replayed or published; copy its verified \
             bytes into a new private (0600) regular file and replace the symlink with it at {} \
             (moving the symlink aside first on case-insensitive filesystems; do not reuse the \
             symlink or modify its target) before running bead again",
            path.display(),
            destination.display(),
        ),
        AttemptDestination::ExactExists => format!(
            "{} is a symlink rather than a canonical attempt filename, and its target holds a \
             valid ownership attempt for {id} that will not be replayed or published; {} already \
             exists, so compare the symlink target with {} and remove the symlink {} from {} \
             without modifying its target only after verifying the canonical regular file at {}",
            path.display(),
            destination.display(),
            destination.display(),
            path.display(),
            claims_dir.display(),
            destination.display(),
        ),
        AttemptDestination::CaseConflict(conflicting) => format!(
            "{} is a symlink rather than a canonical attempt filename, and its target holds a \
             valid ownership attempt for {id} that will not be replayed or published; {} \
             conflicts with the canonical name {}, so compare the symlink target and {}, copy the \
             verified attempt into a new private (0600) regular file at {} without reusing the \
             symlink or modifying its target, and only then remove the symlink {} and any \
             leftover file out of {}",
            path.display(),
            conflicting.display(),
            destination.display(),
            conflicting.display(),
            destination.display(),
            path.display(),
            claims_dir.display(),
        ),
        AttemptDestination::Aliased => format!(
            "{} is a symlink rather than a canonical attempt filename, and its target holds a \
             valid ownership attempt for {id} that will not be replayed or published; {} already \
             resolves to an existing entry in {}, so compare it with the symlink target, copy the \
             verified attempt into a new private (0600) regular file at {} without reusing the \
             symlink or modifying its target, and only then remove the symlink {} from {}",
            path.display(),
            destination.display(),
            claims_dir.display(),
            destination.display(),
            path.display(),
            claims_dir.display(),
        ),
        AttemptDestination::Fresh => format!(
            "{} is a symlink rather than a canonical attempt filename, and its target holds a \
             valid ownership attempt that will not be replayed or published; copy its verified \
             bytes into a new private (0600) regular file at {} (do not reuse the symlink or \
             modify its target) and remove the symlink {} before running bead again",
            path.display(),
            destination.display(),
            path.display(),
        ),
    }
}
