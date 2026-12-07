use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use crate::error::Error;
use crate::fs::target_exists;

use super::inspect::{MAX_INSPECT_LINE_BYTES, SourceKind};
use super::recovery::{first_other_ci_match, same_ascii_name};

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

pub(super) fn damaged_attempt_message(
    path: &Path,
    claims_dir: &Path,
    replica: &str,
    own_count: usize,
    kind: SourceKind,
) -> String {
    let summary = if own_count > 0 {
        let events_word = if own_count == 1 { "event" } else { "events" };
        format!(
            "mixes {own_count} valid ownership {events_word} for {replica} with damaged or \
             incomplete lines"
        )
    } else {
        format!("contains damaged or incomplete ownership records in {replica}'s claims directory")
    };
    match kind {
        SourceKind::RegularFile => format!(
            "{} is not a canonical attempt filename and {summary}, so it will not be applied; \
             preserve {}, compare it against a trusted journal or published commit, restore only \
             whole verified attempts as private (0600) regular files at their canonical \
             claims/<event-id>.json path without overwriting existing attempts, and only then \
             move {} out of {}",
            path.display(),
            path.display(),
            path.display(),
            claims_dir.display(),
        ),
        SourceKind::Symlink => format!(
            "{} is a symlink rather than a canonical attempt filename, and its target {summary}, \
             so it will not be applied; preserve the symlink target, compare it against a trusted \
             journal or published commit, restore only whole verified attempts as new private \
             (0600) regular files at their canonical claims/<event-id>.json path without \
             overwriting existing attempts or modifying the symlink target, and only then remove \
             the symlink {} from {}",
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
             restore only whole verified attempts from a trusted journal or published commit as \
             private (0600) regular files at their canonical claims/<event-id>.json path without \
             overwriting existing attempts, and only then move {} out of {}",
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

pub(super) fn multi_event_attempt_message(
    path: &Path,
    claims_dir: &Path,
    replica: &str,
    first_id: &str,
    count: usize,
    kind: SourceKind,
) -> String {
    match kind {
        SourceKind::RegularFile => format!(
            "{} is not a canonical attempt filename and holds {count} valid ownership events for \
             {replica} starting with {first_id} that may be one multi-event attempt or multiple \
             concatenated attempts; preserve {}, verify the whole file and its attempt boundaries \
             against a trusted journal or published commit before installing each verified \
             immutable attempt as a private (0600) regular file at its canonical \
             claims/<event-id>.json path (moving {} to a temporary name first on \
             case-insensitive/aliasing filesystems and without overwriting existing attempts), \
             and only then remove the leftover temporary file from {}",
            path.display(),
            path.display(),
            path.display(),
            claims_dir.display(),
        ),
        SourceKind::Symlink => format!(
            "{} is a symlink rather than a canonical attempt filename, and its target holds \
             {count} valid ownership events for {replica} starting with {first_id} that may be \
             one multi-event attempt or multiple concatenated attempts; preserve the symlink \
             target, verify the whole file and its attempt boundaries against a trusted journal \
             or published commit before copying each verified immutable attempt into a new \
             private (0600) regular file at its canonical claims/<event-id>.json path (moving the \
             symlink to a temporary name first on case-insensitive/aliasing filesystems; do not \
             reuse the symlink, overwrite existing attempts, or modify its target), and only then \
             remove the temporary symlink from {}",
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
             will not be replayed or published; rename {} to {} with mode 0600 (through a \
             temporary name on case-insensitive filesystems) before running bead again",
            path.display(),
            path.display(),
            destination.display(),
        ),
        AttemptDestination::ExactExists => format!(
            "{} is not a canonical attempt filename, but holds a valid ownership attempt for {id} \
             that will not be replayed or published; {} already exists, so compare both files and \
             move or remove {} out of {} only after verifying the canonical private (0600) copy \
             at {}",
            path.display(),
            destination.display(),
            path.display(),
            claims_dir.display(),
            destination.display(),
        ),
        AttemptDestination::CaseConflict(conflicting) => format!(
            "{} is not a canonical attempt filename, but holds a valid ownership attempt for {id} \
             that will not be replayed or published; {} conflicts with the canonical name {}, so \
             move {} and {} to distinct temporary names first, compare them, install the verified \
             attempt as a private (0600) regular file at {}, and only then remove the temporary \
             files from {}",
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
             {} (which may alias {}), so move {} to a distinct temporary name first, compare it \
             with any remaining entry at {}, install and verify the canonical private (0600) \
             regular file at {}, and clean up only the temporary name once verified",
            path.display(),
            destination.display(),
            claims_dir.display(),
            path.display(),
            path.display(),
            destination.display(),
            destination.display(),
        ),
        AttemptDestination::Fresh => format!(
            "{} is not a canonical attempt filename, but holds a valid ownership attempt that \
             will not be replayed or published; rename {} to {} with mode 0600 before running \
             bead again",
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
             without modifying its target only after verifying the canonical private (0600) \
             regular file at {}",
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
             conflicts with the canonical name {}, so move the symlink {} and {} to distinct \
             temporary names first, compare them, copy the verified attempt into a new private \
             (0600) regular file at {} without reusing the symlink or modifying its target, and \
             only then remove the temporary files from {}",
            path.display(),
            conflicting.display(),
            destination.display(),
            path.display(),
            conflicting.display(),
            destination.display(),
            claims_dir.display(),
        ),
        AttemptDestination::Aliased => format!(
            "{} is a symlink rather than a canonical attempt filename, and its target holds a \
             valid ownership attempt for {id} that will not be replayed or published; {} already \
             resolves to an existing entry in {} (which may alias {}), so move the symlink {} to \
             a distinct temporary name first, compare its target with any remaining entry at {}, \
             copy the verified attempt into a new private (0600) regular file at {} without \
             reusing the symlink or modifying its target, and remove only the temporary symlink \
             name once verified",
            path.display(),
            destination.display(),
            claims_dir.display(),
            path.display(),
            path.display(),
            destination.display(),
            destination.display(),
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
