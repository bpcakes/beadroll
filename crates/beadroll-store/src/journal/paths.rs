mod attempt_recovery;
mod inspect;
mod recovery;

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};

use beadroll_core::id::is_replica_id;
use beadroll_core::published::{is_attempt_file, is_segment_file};

use crate::error::Error;
use crate::fs::{EntryPresence, check_exact_entry, check_exact_leaf, dir_entries};
use crate::layout;
use crate::workspace::Workspace;

pub(crate) use inspect::UnrelatedFiles;

use attempt_recovery::{
    attempt_too_large_message, canonical_attempt_message, classify_attempt_destination,
    damaged_attempt_message, mixed_replica_attempt_message, multi_event_attempt_message,
};
use inspect::{
    AttemptOutcome, MAX_INSPECT_LINE_BYTES, SegmentOutcome, inspect_attempt, inspect_segment,
};
use recovery::{segment_recovery_message, segment_recovery_target, segment_too_large_message};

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

pub(crate) fn is_excluded_attempt_name(path: &Path) -> bool {
    ends_with_ascii_ci(path, b".json")
}

pub(super) fn replica_segments(
    ws: &Workspace,
    folder: &Path,
    replica: &str,
) -> Result<Vec<PathBuf>, Error> {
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
    ws.unrelated_segments
        .borrow_mut()
        .prune_dir(folder, &excluded);
    for path in excluded {
        let cached = ws.unrelated_segments.borrow().get(folder, path);
        let (outcome, next_stamp) =
            match inspect_segment(path, replica, MAX_INSPECT_LINE_BYTES, cached) {
                Ok(result) => result,
                Err(error) => {
                    if cached.is_some() {
                        ws.unrelated_segments.borrow_mut().remove(folder, path);
                    }
                    return Err(error);
                }
            };
        if next_stamp != cached {
            ws.unrelated_segments
                .borrow_mut()
                .update(folder, path, cached, next_stamp);
        }
        let (count, kind) = match outcome {
            SegmentOutcome::Unrelated => continue,
            SegmentOutcome::Events { count, kind } => (count, kind),
            SegmentOutcome::TooLarge { kind } => {
                return Err(Error::io_message(segment_too_large_message(
                    path, folder, kind,
                )));
            }
        };
        let recovery = segment_recovery_target(folder, path, &all_entries, &numbered)?;
        return Err(Error::io_message(segment_recovery_message(
            path, count, kind, recovery,
        )));
    }
    Ok(numbered)
}

pub(crate) fn check_excluded_attempt(
    claims_dir: &Path,
    replica: &str,
    path: &Path,
    all_entries: Option<&[PathBuf]>,
    unrelated: &mut UnrelatedFiles,
) -> Result<(), Error> {
    if !is_excluded_attempt_name(path) {
        return Ok(());
    }
    let cached = unrelated.get(claims_dir, path);
    let (outcome, next_stamp) = match inspect_attempt(path, replica, MAX_INSPECT_LINE_BYTES, cached)
    {
        Ok(result) => result,
        Err(error) => {
            if cached.is_some() {
                unrelated.remove(claims_dir, path);
            }
            return Err(error);
        }
    };
    unrelated.update(claims_dir, path, cached, next_stamp);
    let (id, kind) = match outcome {
        AttemptOutcome::Unrelated => return Ok(()),
        AttemptOutcome::TooLarge { kind } => {
            return Err(Error::io_message(attempt_too_large_message(
                path, claims_dir, kind,
            )));
        }
        AttemptOutcome::Damaged { own_count, kind } => {
            return Err(Error::io_message(damaged_attempt_message(
                path, claims_dir, replica, own_count, kind,
            )));
        }
        AttemptOutcome::MixedReplica { own_count, kind } => {
            return Err(Error::io_message(mixed_replica_attempt_message(
                path, claims_dir, replica, own_count, kind,
            )));
        }
        AttemptOutcome::MultiEvent {
            first_id,
            count,
            kind,
        } => {
            return Err(Error::io_message(multi_event_attempt_message(
                path, claims_dir, replica, &first_id, count, kind,
            )));
        }
        AttemptOutcome::Canonical { id, kind } => (id, kind),
    };
    let loaded;
    let entries = match all_entries {
        Some(entries) => entries,
        None => {
            loaded = dir_entries(claims_dir)?;
            &loaded
        }
    };
    let expected_name = format!("{id}.json");
    let (destination, target) =
        classify_attempt_destination(claims_dir, path, entries, &expected_name)?;
    Err(Error::io_message(canonical_attempt_message(
        path,
        claims_dir,
        &id,
        &destination,
        kind,
        target,
    )))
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
mod tests;
