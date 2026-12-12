mod inspect;

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};

use beadroll_core::id::ReplicaId;
use beadroll_core::journal::JournalOrder;
use beadroll_core::published::{JournalEntryPath, is_segment_file};

use crate::error::Error;
use crate::fs::{
    EntryPresence, ExactEntryCache, check_exact_directory, check_exact_leaf, check_real_directory,
    dir_entries, entry_type,
};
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
            reject_symlink_segment(path)?;
            numbered.push(path.clone());
        } else if ends_with_ascii_ci(path, b".jsonl") {
            excluded.push(path);
        }
    }
    ws.unrelated_segments
        .borrow_mut()
        .prune_dir(folder, &excluded);
    for path in excluded {
        let outcome = ws.unrelated_segments.borrow_mut().inspect(
            folder,
            path,
            settled_before,
            inspect_segment,
        )?;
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
    replica: ReplicaId,
    path: &Path,
    now_ns: i128,
    unrelated: &mut UnrelatedFiles,
) -> Result<(), Error> {
    if !is_excluded_attempt_name(path) {
        return Ok(());
    }
    let settled_before = now_ns.saturating_sub(SETTLE_MARGIN_NS);
    let outcome = unrelated.inspect(claims_dir, path, settled_before, inspect_attempt)?;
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

pub(super) fn validated_replica_folder(
    ws: &Workspace,
    replica: ReplicaId,
) -> Result<PathBuf, Error> {
    let replica = replica.as_str();
    if check_real_directory(&ws.events_dir)? == EntryPresence::Present {
        let _ = check_exact_directory(&ws.events_dir, replica)?;
    }
    Ok(ws.events_dir.join(replica))
}

pub(super) fn reject_symlink_segment(path: &Path) -> Result<(), Error> {
    match entry_type(path)? {
        Some(kind) if kind.is_symlink() => Err(Error::io_message(format!(
            "cannot use {}: segment files must be regular files, not symbolic links; remove or \
             replace it and try again",
            path.display()
        ))),
        Some(_) | None => Ok(()),
    }
}

pub(crate) fn symlink_attempt_error(path: &Path) -> Error {
    Error::io_message(format!(
        "cannot use {}: attempt files must be regular files, not symbolic links; remove or \
         replace it and try again",
        path.display()
    ))
}

pub(crate) fn non_regular_attempt_error(path: &Path) -> Error {
    Error::io_message(format!(
        "cannot use {}: expected a regular attempt file; move or remove it and try again",
        path.display()
    ))
}

fn check_attempt_leaf_kind(path: &Path) -> Result<(), Error> {
    match entry_type(path)? {
        Some(kind) if kind.is_file() => Ok(()),
        Some(kind) if kind.is_symlink() => Err(symlink_attempt_error(path)),
        Some(_) => Err(non_regular_attempt_error(path)),
        None => Ok(()),
    }
}

pub fn check_journal_destinations<'a>(
    ws: &Workspace,
    targets: impl IntoIterator<Item = JournalEntryPath<'a>>,
) -> Result<(), Error> {
    let mut cache = ExactEntryCache::default();
    let mut events_checked = false;
    for target in targets {
        if !events_checked {
            if check_real_directory(&ws.events_dir)? == EntryPresence::Absent {
                return Ok(());
            }
            events_checked = true;
        }
        if cache.check_directory(&ws.events_dir, target.replica.as_str())? == EntryPresence::Absent
        {
            continue;
        }
        let machine_dir = ws.events_dir.join(target.replica.as_str());
        match target.kind {
            JournalOrder::Sequenced => {
                if cache.check(&machine_dir, target.file)? == EntryPresence::Present {
                    reject_symlink_segment(&machine_dir.join(target.file))?;
                }
            }
            JournalOrder::Attempt => {
                if cache.check_directory(&machine_dir, layout::CLAIMS)? == EntryPresence::Present {
                    let claims_dir = machine_dir.join(layout::CLAIMS);
                    if cache.check(&claims_dir, target.file)? == EntryPresence::Present {
                        check_attempt_leaf_kind(&claims_dir.join(target.file))?;
                    }
                }
            }
        }
    }
    Ok(())
}

pub(super) fn check_pending_attempt_path(ws: &Workspace, path: &Path) -> Result<(), Error> {
    if check_real_directory(&super::pending_dir(ws))? == EntryPresence::Present {
        check_attempt_leaf_kind(path)?;
    }
    Ok(())
}

pub(super) fn check_confirmed_attempt_path(
    ws: &Workspace,
    machine: ReplicaId,
    file: &str,
    path: &Path,
) -> Result<(), Error> {
    let machine = machine.as_str();
    if check_real_directory(&ws.events_dir)? == EntryPresence::Absent {
        return Ok(());
    }
    if check_exact_directory(&ws.events_dir, machine)? == EntryPresence::Absent {
        return Ok(());
    }
    let machine_dir = ws.events_dir.join(machine);
    if check_exact_directory(&machine_dir, layout::CLAIMS)? == EntryPresence::Absent {
        return Ok(());
    }
    let claims_dir = machine_dir.join(layout::CLAIMS);
    if ws.holding() && ws.claims.borrow().has_exact_file(&claims_dir, path) {
        check_attempt_leaf_kind(path)?;
        return Ok(());
    }
    if check_exact_leaf(&claims_dir, file)? == EntryPresence::Present {
        check_attempt_leaf_kind(path)?;
    }
    Ok(())
}

pub fn check_attempt_target(ws: &Workspace, path: &Path) -> Result<(), Error> {
    super::AttemptTarget::parse(ws, path)?.check(ws).map(drop)
}

#[cfg(test)]
mod tests;
