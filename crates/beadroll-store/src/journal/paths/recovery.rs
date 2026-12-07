use std::ffi::OsStr;
use std::io;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

use beadroll_core::published::is_segment_file;
use beadroll_core::text::parse_integer;
use beadroll_git::IoError;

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

fn same_underlying_file(source: &Path, dest_meta: &std::fs::Metadata) -> Result<bool, Error> {
    let source_meta = match std::fs::metadata(source) {
        Ok(meta) => meta,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(IoError::at(&error, source).into()),
    };
    Ok(source_meta.dev() == dest_meta.dev() && source_meta.ino() == dest_meta.ino())
}

pub(super) enum SegmentRecovery {
    Fresh(PathBuf),
    CaseRename(PathBuf),
    AppendOnly(PathBuf),
    TornDestination(PathBuf),
    AliasedDestination(PathBuf),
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
    let Some(last) = numbered.last() else {
        return Ok(SegmentRecovery::Manual(folder.to_path_buf()));
    };
    let last_lmeta = match std::fs::symlink_metadata(last) {
        Ok(meta) => meta,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(SegmentRecovery::Manual(folder.to_path_buf()));
        }
        Err(error) => return Err(IoError::at(&error, last).into()),
    };
    if !last_lmeta.file_type().is_file() || same_underlying_file(source, &last_lmeta)? {
        return Ok(SegmentRecovery::AliasedDestination(last.clone()));
    }
    if crate::journal::ends_whole(last)? {
        Ok(SegmentRecovery::AppendOnly(last.clone()))
    } else {
        Ok(SegmentRecovery::TornDestination(last.clone()))
    }
}

pub(super) fn segment_too_large_message(path: &Path, folder: &Path, kind: SourceKind) -> String {
    match kind {
        SourceKind::RegularFile => format!(
            "{} is not a numbered journal segment and holds a JSON object line larger than \
             {MAX_INSPECT_LINE_BYTES} bytes, so bead cannot safely classify whether it contains \
             journal events; inspect {} and move it out of {} (or recover any journal events into \
             a private (0600) numbered segment) before running bead again",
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
             will not be replayed or published; append its JSONL event lines into a private \
             (0600) file at {} (or rename it to that unused path with mode 0600 if it holds only \
             journal events) and remove {} before running bead again",
            path.display(),
            destination.display(),
            path.display(),
        ),
        SegmentRecovery::CaseRename(destination) => format!(
            "{} is not a canonical numbered journal segment, but holds {count} journal \
             {events_word} that will not be replayed or published; restore its original bytes \
             intact at {} with mode 0600 (renaming through a temporary name on case-insensitive \
             filesystems) and compare against the published tip before making any edits (do not \
             alter or drop already-published bytes, which causes JOURNAL_FORK)",
            path.display(),
            destination.display(),
        ),
        SegmentRecovery::AppendOnly(existing) => format!(
            "{} is not a numbered journal segment, but holds {count} journal {events_word} that \
             will not be replayed or published; append its JSONL event lines to the existing \
             segment {} (do not overwrite {}; keep mode 0600) and remove {} before running bead \
             again",
            path.display(),
            existing.display(),
            existing.display(),
            path.display(),
        ),
        SegmentRecovery::TornDestination(existing) => format!(
            "{} is not a numbered journal segment, but holds {count} journal {events_word} that \
             will not be replayed or published; {} has an unterminated or torn final line, so \
             preserve both files until {}'s tail is repaired, then append {}'s valid JSONL event \
             lines to {} (keeping mode 0600) and remove {} before running bead again",
            path.display(),
            existing.display(),
            existing.display(),
            path.display(),
            existing.display(),
            path.display(),
        ),
        SegmentRecovery::AliasedDestination(existing) => format!(
            "{} is not a numbered journal segment, but holds {count} journal {events_word} that \
             will not be replayed or published; {} is not an independent regular segment file (it \
             is a symlink or aliases {}), so do not append directly to {}; copy the verified \
             JSONL event lines into a separate new private (0600) regular file without modifying \
             any symlink target, verify all events are intact, and move or remove {} before \
             running bead again",
            path.display(),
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
             published prefix causes JOURNAL_FORK), place any unpublished events into a private \
             (0600) unused ordered numbered segment where possible, and remove {} only after \
             verifying all events are intact",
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
             segments, which causes JOURNAL_FORK), place recovered events into a private (0600) \
             unused ordered numbered segment where possible, and remove {} only after verifying \
             all events are intact",
            path.display(),
            dir.display(),
            path.display(),
        ),
        SegmentRecovery::Manual(dir) => format!(
            "{} is not a numbered journal segment, but holds {count} journal {events_word} that \
             will not be replayed or published; move its JSONL event lines into an unused private \
             (0600) numbered .jsonl segment in {} and remove {} before running bead again",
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
    let shown = path.display();
    match recovery {
        SegmentRecovery::Fresh(destination) => format!(
            "{shown} is a symlink rather than a numbered journal segment, and its target holds \
             {count} journal {events_word} that will not be replayed or published; copy its \
             verified JSONL event lines into a new private (0600) regular file at {} (do not \
             reuse the symlink or modify its target) and remove the symlink {shown} before \
             running bead again",
            destination.display(),
        ),
        SegmentRecovery::CaseRename(destination) => format!(
            "{shown} is a symlink rather than a canonical numbered journal segment, and its target \
             holds {count} journal {events_word} that will not be replayed or published; copy its \
             original bytes intact into a new private (0600) regular file and replace the symlink \
             with it at {} (moving the symlink aside first on case-insensitive filesystems; do not \
             reuse the symlink or modify its target), then compare against the published tip \
             before making any edits (do not alter or drop already-published bytes, which causes \
             JOURNAL_FORK)",
            destination.display(),
        ),
        SegmentRecovery::AppendOnly(existing) => {
            let dest = existing.display();
            format!(
                "{shown} is a symlink rather than a numbered journal segment, and its target holds \
                 {count} journal {events_word} that will not be replayed or published; copy its \
                 verified JSONL event lines onto the end of existing segment {dest} (do not \
                 overwrite {dest} or modify the symlink target; keep mode 0600) and remove the \
                 symlink {shown} before running bead again"
            )
        }
        SegmentRecovery::TornDestination(existing) => {
            let dest = existing.display();
            format!(
                "{shown} is a symlink rather than a numbered journal segment, and its target holds \
                 {count} journal {events_word} that will not be replayed or published; {dest} has \
                 an unterminated or torn final line, so preserve both the symlink target and \
                 {dest} until {dest}'s tail is repaired, then copy {shown}'s verified JSONL event \
                 lines onto the end of {dest} (keeping mode 0600) without modifying the symlink \
                 target and remove the symlink {shown} before running bead again"
            )
        }
        SegmentRecovery::AliasedDestination(existing) => {
            let dest = existing.display();
            format!(
                "{shown} is a symlink rather than a numbered journal segment, and its target holds \
                 {count} journal {events_word} that will not be replayed or published; {dest} is \
                 not an independent regular segment file (it is a symlink or aliases {shown}'s \
                 target), so do not append directly to {dest}; copy the verified JSONL event lines \
                 into a separate new private (0600) regular file without reusing any symlink or \
                 modifying its target, verify all events are intact, and remove the symlink \
                 {shown} before running bead again"
            )
        }
        SegmentRecovery::Ambiguous {
            conflicting,
            canonical,
        } => {
            let other = conflicting.display();
            format!(
                "{shown} is a symlink rather than a canonical numbered journal segment, and its \
                 target holds {count} journal {events_word} that will not be replayed or \
                 published; {other} already occupies its sequence slot ({}), so preserve both the \
                 symlink target and {other}, compare them against the published tip without \
                 editing or prepending before any already-published bytes in {other} (changing a \
                 published prefix causes JOURNAL_FORK), copy any unpublished events into a new \
                 private (0600) regular file at an unused ordered numbered segment where possible \
                 without reusing the symlink or modifying its target, and remove the symlink \
                 {shown} only after verifying all events are intact",
                canonical.display(),
            )
        }
        SegmentRecovery::ManualOrder(dir) => format!(
            "{shown} is a symlink rather than a numbered journal segment, and its target holds \
             {count} journal {events_word} whose filename sorts before existing numbered segments in \
             {}; preserve its target, compare it against the published tip and inspect its causal \
             order (do not append it at the end blindly and do not edit or prepend before any \
             already-published bytes in existing segments, which causes JOURNAL_FORK), copy \
             recovered events into a new private (0600) regular file at an unused ordered numbered \
             segment where possible without reusing the symlink or modifying its target, and \
             remove the symlink {shown} only after verifying all events are intact",
            dir.display(),
        ),
        SegmentRecovery::Manual(dir) => format!(
            "{shown} is a symlink rather than a numbered journal segment, and its target holds \
             {count} journal {events_word} that will not be replayed or published; copy its \
             verified JSONL event lines into a new private (0600) regular file at an unused \
             numbered .jsonl segment in {} (do not reuse the symlink or modify its target) and \
             remove the symlink {shown} before running bead again",
            dir.display(),
        ),
    }
}
