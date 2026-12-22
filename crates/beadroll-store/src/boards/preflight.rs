use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};

use beadroll_core::id::ReplicaId;
use beadroll_core::published::is_segment_file;
use beadroll_git::IoError;

use super::binding::BoardBinding;
use super::hash::git_blob_oid_from_file;
use super::meta::{BoardMeta, PublishedState};
use super::sweep::SegmentTemps;
use crate::error::Error;
use crate::fs::{dir_entries, entry_type, is_real_directory, open_regular, reject_symlink_dir};
use crate::journal::segment_ends_cleanly;
use crate::layout;

enum RecoveryKind {
    UncertainPush,
    PublicationDirty,
    Rekey,
    Archive,
}

const PUBLICATION_MARKERS: [(&str, RecoveryKind); 2] = [
    (layout::BOARD_UNCERTAIN_PUSH, RecoveryKind::UncertainPush),
    (
        layout::BOARD_PUBLICATION_DIRTY,
        RecoveryKind::PublicationDirty,
    ),
];

fn is_recovery_archive(path: &Path) -> bool {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    name.contains(".fork-") || name.contains(".torn-")
}

fn existing_events_dir(store_dir: &Path) -> Result<Option<PathBuf>, Error> {
    let path = store_dir.join(layout::EVENTS);
    if entry_type(&path)?.is_none() {
        return Ok(None);
    }
    reject_symlink_dir(&path)?;
    Ok(Some(path))
}

fn visit_recovery_artifacts(
    store_dir: &Path,
    temps: SegmentTemps,
    mut found: impl FnMut(RecoveryKind, &Path) -> Result<(), Error>,
) -> Result<(), Error> {
    for (marker, kind) in PUBLICATION_MARKERS {
        let path = store_dir.join(marker);
        if entry_type(&path)?.is_some() {
            found(kind, &path)?;
        }
    }
    for entry in dir_entries(store_dir)? {
        let Some(name) = entry.file_name() else {
            continue;
        };
        let bytes = name.as_bytes();
        if bytes.starts_with(layout::BOARD_REKEY_PREFIX.as_bytes())
            && !bytes.starts_with(layout::BOARD_REKEY_CLEANUP_PREFIX.as_bytes())
        {
            found(RecoveryKind::Rekey, &entry)?;
        } else if is_recovery_archive(&entry) {
            found(RecoveryKind::Archive, &entry)?;
        }
    }

    let Some(events_dir) = existing_events_dir(store_dir)? else {
        return Ok(());
    };
    for entry in dir_entries(&events_dir)? {
        if is_recovery_archive(&entry) {
            found(RecoveryKind::Archive, &entry)?;
            continue;
        }
        reject_symlink_dir(&entry)?;
        if is_real_directory(&entry)? {
            let replica = entry
                .file_name()
                .and_then(|n| n.to_str())
                .filter(|name| temps == SegmentTemps::Sweep && ReplicaId::parse(name).is_some());
            let mut pinned = None;
            for file in dir_entries(&entry)? {
                if let Some(replica) = replica
                    && let Some(name) = file.file_name().and_then(|n| n.to_str())
                    && name.starts_with('.')
                    && name.ends_with(".tmp")
                {
                    if pinned.is_none() {
                        pinned = super::io::open_existing_subdir_nofollow(&events_dir, replica)?;
                    }
                    if let Some((fd, _)) = &pinned
                        && temps.remove_at(fd, name)
                    {
                        continue;
                    }
                }
                if is_recovery_archive(&file) {
                    found(RecoveryKind::Archive, &file)?;
                }
            }
        }
    }
    Ok(())
}

/// Inspect a board store for recovery artifacts using no-follow metadata checks, matching the
/// exact markers and directory boundaries enforced by `forget_board`.
pub fn inspect_recovery_artifacts(store_dir: &Path) -> Result<Vec<String>, Error> {
    let mut artifacts = Vec::new();
    visit_recovery_artifacts(store_dir, SegmentTemps::Keep, |_, path| {
        let relative = path.strip_prefix(store_dir).unwrap_or(path);
        artifacts.push(relative.to_string_lossy().into_owned());
        Ok(())
    })?;
    artifacts.sort();
    artifacts.dedup();
    Ok(artifacts)
}

pub(super) fn ensure_no_recovery_artifacts(
    store_dir: &Path,
    sync_command: &str,
) -> Result<(), Error> {
    visit_recovery_artifacts(store_dir, SegmentTemps::Sweep, |kind, path| {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        Err(Error::Config(match kind {
            RecoveryKind::UncertainPush => format!(
                "board has an unreconciled uncertain push (uncertain-push.json); run `{sync_command}` or pass `--force`"
            ),
            RecoveryKind::PublicationDirty => format!(
                "board publication state has not been reconciled after an incomplete or failed fetch (publication-dirty); run `{sync_command}` or pass `--force`"
            ),
            RecoveryKind::Rekey => format!(
                "board has an unfinished rekey staging directory ({name}); complete recovery or pass `--force`"
            ),
            RecoveryKind::Archive => {
                format!("board has recovery artifact {name:?}; inspect it or pass `--force`")
            }
        }))
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Unpublished {
    Tail,
    Segment,
    Writes,
    Digest,
}

impl Unpublished {
    fn refusal(self, segment: &str, sync_command: &str) -> Error {
        let found = match self {
            Self::Tail => format!("board segment {segment} has an unrepaired tail"),
            Self::Segment => format!("board has unpublished local segment {segment}"),
            Self::Writes => format!("board has unpublished local writes in {segment}"),
            Self::Digest => format!("board segment {segment} differs from last published digest"),
        };
        Error::Config(format!("{found}; run `{sync_command}` or pass `--force`"))
    }
}

fn unpublished_in(
    file_path: &Path,
    segment: &str,
    binding: &BoardBinding,
    confirmed: Option<&PublishedState>,
) -> Result<Option<Unpublished>, Error> {
    let (mut file, meta) =
        open_regular(file_path, "segment").map_err(|err| IoError::at(&err, file_path))?;
    let len = meta.len();
    if !segment_ends_cleanly(&mut file, file_path, len)? {
        return Ok(Some(Unpublished::Tail));
    }
    let Some(expected) = confirmed.and_then(|state| state.segments.get(segment)) else {
        return Ok(Some(Unpublished::Segment));
    };
    if expected.len != len {
        return Ok(Some(Unpublished::Writes));
    }
    let actual_oid = git_blob_oid_from_file(binding.object_format, &mut file, file_path, len)?;
    Ok((actual_oid != expected.oid).then_some(Unpublished::Digest))
}

pub(super) fn ensure_all_segments_published(
    store_dir: &Path,
    binding: &BoardBinding,
    sync_command: &str,
) -> Result<(), Error> {
    let Some(events_dir) = existing_events_dir(store_dir)? else {
        return Ok(());
    };
    let meta = BoardMeta::read(store_dir)?;
    let confirmed = meta.published_for(binding);

    for folder in dir_entries(&events_dir)? {
        reject_symlink_dir(&folder)?;
        let Some(replica_name) = folder.file_name().and_then(|n| n.to_str()) else {
            return Err(Error::Config(format!(
                "board events directory contains unexpected entry {}; inspect it or pass `--force`",
                folder.display()
            )));
        };
        if ReplicaId::parse(replica_name).is_none() || !is_real_directory(&folder)? {
            return Err(Error::Config(format!(
                "board events directory contains unexpected entry {replica_name:?}; inspect it or pass `--force`"
            )));
        }
        for file_path in dir_entries(&folder)? {
            let Some(file_name) = file_path.file_name().and_then(|n| n.to_str()) else {
                return Err(Error::Config(format!(
                    "board replica directory events/{replica_name} contains unexpected entry {}; inspect it or pass `--force`",
                    file_path.display()
                )));
            };
            if !is_segment_file(file_name) {
                return Err(Error::Config(format!(
                    "board replica directory events/{replica_name} contains unexpected file {file_name:?}; inspect it or pass `--force`"
                )));
            }
            let segment = format!("events/{replica_name}/{file_name}");
            if let Some(found) = unpublished_in(&file_path, &segment, binding, confirmed)? {
                return Err(found.refusal(&segment, sync_command));
            }
        }
    }
    Ok(())
}

fn replica_folder_has_unpublished(
    folder: &Path,
    replica_name: &str,
    binding: &BoardBinding,
    confirmed: Option<&PublishedState>,
) -> Result<bool, Error> {
    reject_symlink_dir(folder)?;
    if !is_real_directory(folder)? {
        return Ok(false);
    }
    for file_path in dir_entries(folder)? {
        let Some(file_name) = file_path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !is_segment_file(file_name) {
            continue;
        }
        let segment = format!("events/{replica_name}/{file_name}");
        if unpublished_in(&file_path, &segment, binding, confirmed)?.is_some() {
            return Ok(true);
        }
    }
    Ok(false)
}

pub(super) fn has_unpublished_local_state(
    store_dir: &Path,
    binding: &BoardBinding,
) -> Result<bool, Error> {
    for (marker, _) in PUBLICATION_MARKERS {
        if entry_type(&store_dir.join(marker))?.is_some() {
            return Ok(true);
        }
    }
    let Some(events_dir) = existing_events_dir(store_dir)? else {
        return Ok(false);
    };
    let meta = BoardMeta::read(store_dir)?;
    let confirmed = meta.published_for(binding);

    // Check own replica first so pending local offline writes short-circuit before scanning
    // foreign replicas.
    let own_name = binding.replica.as_str();
    let own_folder = events_dir.join(own_name);
    if entry_type(&own_folder)?.is_some()
        && replica_folder_has_unpublished(&own_folder, own_name, binding, confirmed)?
    {
        return Ok(true);
    }

    for folder in dir_entries(&events_dir)? {
        reject_symlink_dir(&folder)?;
        let Some(replica_name) = folder.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if replica_name == own_name || ReplicaId::parse(replica_name).is_none() {
            continue;
        }
        if replica_folder_has_unpublished(&folder, replica_name, binding, confirmed)? {
            return Ok(true);
        }
    }
    Ok(false)
}
