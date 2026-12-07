mod inspect;

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Component, Path, PathBuf};

use beadroll_core::id::is_replica_id;
use beadroll_core::published::{is_attempt_file, is_segment_file};

use crate::error::Error;
use crate::fs::{EntryPresence, check_exact_entry, check_exact_leaf, dir_entries};
use crate::layout;
use crate::workspace::Workspace;

pub(crate) use inspect::UnrelatedFiles;

use inspect::{
    AttemptOutcome, MAX_INSPECT_LINE_BYTES, SETTLE_MARGIN_NS, SegmentOutcome, inspect_attempt,
    inspect_segment,
};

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

pub(super) fn replica_segments(ws: &Workspace, folder: &Path) -> Result<Vec<PathBuf>, Error> {
    let settled_before = ws.settings.clock.real_ns().saturating_sub(SETTLE_MARGIN_NS);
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
            match inspect_segment(path, MAX_INSPECT_LINE_BYTES, cached, settled_before) {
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
        let shown = path.display();
        match outcome {
            SegmentOutcome::Unrelated => continue,
            SegmentOutcome::Events(count) => {
                let events_word = if count == 1 { "event" } else { "events" };
                return Err(Error::io_message(format!(
                    "{shown} is not a canonical numbered journal segment, but holds {count} \
                     journal {events_word} that bead will not replay or publish; move {shown} out \
                     of {} (without modifying any symlink target), compare it against the \
                     published tip, and recover any missing events into private (0600) canonical \
                     numbered regular files without altering already-published bytes",
                    folder.display(),
                )));
            }
            SegmentOutcome::TooLarge => {
                return Err(Error::io_message(format!(
                    "{shown} is not a canonical numbered journal segment and holds a JSON object \
                     line larger than {MAX_INSPECT_LINE_BYTES} bytes, so bead cannot classify \
                     whether it contains journal events; move {shown} out of {} (without \
                     modifying any symlink target) to inspect it before running bead again",
                    folder.display(),
                )));
            }
        }
    }
    Ok(numbered)
}

pub(crate) fn check_excluded_attempt(
    claims_dir: &Path,
    replica: &str,
    path: &Path,
    now_ns: i128,
    unrelated: &mut UnrelatedFiles,
) -> Result<(), Error> {
    if !is_excluded_attempt_name(path) {
        return Ok(());
    }
    let settled_before = now_ns.saturating_sub(SETTLE_MARGIN_NS);
    let cached = unrelated.get(claims_dir, path);
    let (outcome, next_stamp) =
        match inspect_attempt(path, MAX_INSPECT_LINE_BYTES, cached, settled_before) {
            Ok(result) => result,
            Err(error) => {
                if cached.is_some() {
                    unrelated.remove(claims_dir, path);
                }
                return Err(error);
            }
        };
    unrelated.update(claims_dir, path, cached, next_stamp);
    let shown = path.display();
    let dir = claims_dir.display();
    let message = match outcome {
        AttemptOutcome::Unrelated => return Ok(()),
        AttemptOutcome::Candidate => format!(
            "{shown} is not a canonical attempt filename, but holds ownership records in \
             {replica}'s claims directory that bead will not replay or publish; move {shown} out \
             of {dir} (without modifying any symlink target), verify whole attempts against a \
             trusted journal or published commit (do not move records into another replica's \
             claims directory by their replica field), and install any verified canonical \
             claims/<event-id>.json files as private (0600) regular files without overwriting \
             existing attempts"
        ),
        AttemptOutcome::Damaged => format!(
            "{shown} is not a canonical attempt filename and holds damaged or incomplete \
             ownership records that bead will not apply; move {shown} out of {dir} (without \
             modifying any symlink target), compare it against a trusted journal or published \
             commit, and restore only verified whole attempts as private (0600) regular files at \
             their canonical claims/<event-id>.json paths without overwriting existing attempts"
        ),
        AttemptOutcome::TooLarge => format!(
            "{shown} is not a canonical attempt filename and holds a JSON object line larger than \
             {MAX_INSPECT_LINE_BYTES} bytes, so bead cannot classify whether it contains \
             ownership records; move {shown} out of {dir} (without modifying any symlink target) \
             to inspect it before running bead again"
        ),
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
    let invalid = || {
        Error::Validation(format!(
            "{} is not a canonical attempt path",
            path.display()
        ))
    };
    if let Ok(rel) = path.strip_prefix(super::pending_dir(ws)) {
        let mut parts = rel.components();
        let Some(Component::Normal(file)) = parts.next() else {
            return Err(invalid());
        };
        if parts.next().is_some() || !file.to_str().is_some_and(is_attempt_file) {
            return Err(invalid());
        }
        return Ok(());
    }
    let Ok(rel) = path.strip_prefix(&ws.events_dir) else {
        return Err(invalid());
    };
    let components: Vec<&str> = rel
        .components()
        .map(|part| match part {
            Component::Normal(name) => name.to_str(),
            _ => None,
        })
        .collect::<Option<Vec<_>>>()
        .ok_or_else(invalid)?;
    let [machine, claims, file] = components.as_slice() else {
        return Err(invalid());
    };
    if !is_replica_id(machine) {
        return Err(Error::Identity(format!(
            "replica id {machine:?} is not eight lowercase hex digits"
        )));
    }
    if *claims != layout::CLAIMS || !is_attempt_file(file) {
        return Err(invalid());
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
