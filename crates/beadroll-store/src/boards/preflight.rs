use std::fs::File;
use std::io::{self, Read as _, Seek as _, SeekFrom};
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

use beadroll_core::id::ReplicaId;
use beadroll_core::published::is_segment_file;
use beadroll_git::IoError;
use rustix::fs::{Mode, OFlags};

use super::binding::BoardBinding;
use super::hash::git_blob_oid_from_file;
use super::meta::{BoardMeta, PublishedState};
use super::sweep::SegmentTemps;
use crate::error::Error;
use crate::fs::{dir_entries, entry_type, is_real_directory, reject_symlink_dir};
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

    let events_dir = store_dir.join(layout::EVENTS);
    if entry_type(&events_dir)?.is_none() {
        return Ok(());
    }
    reject_symlink_dir(&events_dir)?;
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

pub(super) fn ensure_no_recovery_artifacts(store_dir: &Path) -> Result<(), Error> {
    visit_recovery_artifacts(store_dir, SegmentTemps::Sweep, |kind, path| {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        Err(Error::Config(match kind {
            RecoveryKind::UncertainPush =>
                "board has an unreconciled uncertain push (uncertain-push.json); run `bead board sync` or pass `--force`"
                    .to_owned(),
            RecoveryKind::PublicationDirty =>
                "board publication state has not been reconciled after an incomplete or failed fetch (publication-dirty); run `bead board sync` or pass `--force`"
                    .to_owned(),
            RecoveryKind::Rekey => format!(
                "board has an unfinished rekey staging directory ({name}); complete recovery or pass `--force`"
            ),
            RecoveryKind::Archive => format!(
                "board has recovery artifact {name:?}; inspect it or pass `--force`"
            ),
        }))
    })
}

fn verify_segment_file(
    file_path: &Path,
    replica_name: &str,
    file_name: &str,
    binding: &BoardBinding,
    confirmed: Option<&PublishedState>,
) -> Result<(), Error> {
    let mut file = rustix::fs::open(
        file_path,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
        Mode::empty(),
    )
    .map(File::from)
    .map_err(|err| IoError::at(&io::Error::from(err), file_path))?;
    let fmeta = file
        .metadata()
        .map_err(|err| IoError::at(&err, file_path))?;
    if !fmeta.file_type().is_file() {
        return Err(IoError::at(
            &io::Error::new(io::ErrorKind::InvalidInput, "segment is not a regular file"),
            file_path,
        )
        .into());
    }
    let len = fmeta.len();
    if len > 0 {
        let mut last = [0u8];
        file.seek(SeekFrom::Start(len - 1))
            .and_then(|_| file.read_exact(&mut last))
            .map_err(|err| IoError::at(&err, file_path))?;
        if last != *b"\n" {
            return Err(Error::Config(format!(
                "board segment events/{replica_name}/{file_name} has an unrepaired tail; run `bead board sync` or pass `--force`"
            )));
        }
    }
    let rel_path = format!("events/{replica_name}/{file_name}");
    let Some(expected) = confirmed.and_then(|state| state.segments.get(&rel_path)) else {
        return Err(Error::Config(format!(
            "board has unpublished local segment {rel_path}; run `bead board sync` or pass `--force`"
        )));
    };
    if expected.len != len {
        return Err(Error::Config(format!(
            "board has unpublished local writes in {rel_path}; run `bead board sync` or pass `--force`"
        )));
    }
    let actual_oid = git_blob_oid_from_file(binding.object_format, &mut file, file_path, len)?;
    if actual_oid != expected.oid {
        return Err(Error::Config(format!(
            "board segment {rel_path} differs from last published digest; run `bead board sync` or pass `--force`"
        )));
    }
    Ok(())
}

pub(super) fn ensure_all_segments_published(
    store_dir: &Path,
    binding: &BoardBinding,
) -> Result<(), Error> {
    let events_dir = store_dir.join(layout::EVENTS);
    match std::fs::symlink_metadata(&events_dir) {
        Ok(_) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(IoError::at(&err, &events_dir).into()),
    }
    reject_symlink_dir(&events_dir)?;
    let meta = BoardMeta::read(store_dir)?;
    let confirmed: Option<&PublishedState> = meta
        .published_state
        .as_ref()
        .filter(|state| state.matches_binding(binding));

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
            verify_segment_file(&file_path, replica_name, file_name, binding, confirmed)?;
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
        match verify_segment_file(&file_path, replica_name, file_name, binding, confirmed) {
            Ok(()) => {}
            Err(Error::Config(_)) => return Ok(true),
            Err(err) => return Err(err),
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
    let events_dir = store_dir.join(layout::EVENTS);
    match std::fs::symlink_metadata(&events_dir) {
        Ok(_) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(IoError::at(&err, &events_dir).into()),
    }
    reject_symlink_dir(&events_dir)?;
    let meta = BoardMeta::read(store_dir)?;
    let confirmed: Option<&PublishedState> = meta
        .published_state
        .as_ref()
        .filter(|state| state.matches_binding(binding));

    // Check own replica first so pending local offline writes short-circuit before scanning
    // foreign replicas.
    let own_name = binding.replica.as_str();
    let own_folder = events_dir.join(own_name);
    match std::fs::symlink_metadata(&own_folder) {
        Ok(_) => {
            if replica_folder_has_unpublished(&own_folder, own_name, binding, confirmed)? {
                return Ok(true);
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(IoError::at(&err, &own_folder).into()),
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
