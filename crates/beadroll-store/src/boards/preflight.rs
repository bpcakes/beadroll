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
use crate::error::Error;
use crate::fs::{dir_entries, is_real_directory, reject_symlink_dir};
use crate::layout;

/// Inspect a board store for recovery artifacts using no-follow metadata checks, matching the
/// exact markers and directory boundaries enforced by `forget_board`.
pub fn inspect_recovery_artifacts(store_dir: &Path) -> Result<Vec<String>, Error> {
    let mut artifacts = Vec::new();
    for marker in [
        layout::BOARD_UNCERTAIN_PUSH,
        layout::BOARD_PUBLICATION_DIRTY,
    ] {
        let path = store_dir.join(marker);
        match std::fs::symlink_metadata(&path) {
            Ok(_) => artifacts.push(marker.to_owned()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(IoError::at(&err, &path).into()),
        }
    }
    for entry in dir_entries(store_dir)? {
        let Some(name) = entry.file_name() else {
            continue;
        };
        if name
            .as_bytes()
            .starts_with(layout::BOARD_REKEY_PREFIX.as_bytes())
            && !name
                .as_bytes()
                .starts_with(layout::BOARD_REKEY_CLEANUP_PREFIX.as_bytes())
        {
            artifacts.push(name.to_string_lossy().into_owned());
            continue;
        }
        let lossy = name.to_string_lossy();
        if lossy.contains(".fork-") || lossy.contains(".torn-") {
            artifacts.push(lossy.into_owned());
        }
    }
    let events_dir = store_dir.join(layout::EVENTS);
    match std::fs::symlink_metadata(&events_dir) {
        Ok(_) => {
            reject_symlink_dir(&events_dir)?;
            for entry in dir_entries(&events_dir)? {
                let name = entry.file_name().unwrap_or_default().to_string_lossy();
                if name.contains(".fork-") || name.contains(".torn-") {
                    artifacts.push(format!("events/{name}"));
                    continue;
                }
                reject_symlink_dir(&entry)?;
                if is_real_directory(&entry)? {
                    for file in dir_entries(&entry)? {
                        let fname = file.file_name().unwrap_or_default().to_string_lossy();
                        if fname.contains(".fork-") || fname.contains(".torn-") {
                            artifacts.push(format!("events/{name}/{fname}"));
                        }
                    }
                }
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(IoError::at(&err, &events_dir).into()),
    }
    artifacts.sort();
    artifacts.dedup();
    Ok(artifacts)
}

pub(super) fn ensure_no_recovery_artifacts(store_dir: &Path) -> Result<(), Error> {
    let uncertain = store_dir.join(layout::BOARD_UNCERTAIN_PUSH);
    match std::fs::symlink_metadata(&uncertain) {
        Ok(_) => {
            return Err(Error::Config(
                "board has an unreconciled uncertain push (uncertain-push.json); run `bead board sync` or pass `--force`"
                    .to_owned(),
            ));
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(IoError::at(&err, &uncertain).into()),
    }
    let dirty = store_dir.join(layout::BOARD_PUBLICATION_DIRTY);
    match std::fs::symlink_metadata(&dirty) {
        Ok(_) => {
            return Err(Error::Config(
                "board publication state has not been reconciled after an incomplete or failed fetch (publication-dirty); run `bead board sync` or pass `--force`"
                    .to_owned(),
            ));
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(IoError::at(&err, &dirty).into()),
    }
    for entry in dir_entries(store_dir)? {
        let Some(name) = entry.file_name() else {
            continue;
        };
        if name
            .as_bytes()
            .starts_with(layout::BOARD_REKEY_PREFIX.as_bytes())
            && !name
                .as_bytes()
                .starts_with(layout::BOARD_REKEY_CLEANUP_PREFIX.as_bytes())
        {
            return Err(Error::Config(format!(
                "board has an unfinished rekey staging directory ({}); complete recovery or pass `--force`",
                name.to_string_lossy()
            )));
        }
        let lossy = name.to_string_lossy();
        if lossy.contains(".fork-") || lossy.contains(".torn-") {
            return Err(Error::Config(format!(
                "board has recovery artifact {lossy:?}; inspect it or pass `--force`"
            )));
        }
    }
    let events_dir = store_dir.join(layout::EVENTS);
    match std::fs::symlink_metadata(&events_dir) {
        Ok(_) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(IoError::at(&err, &events_dir).into()),
    }
    reject_symlink_dir(&events_dir)?;
    for entry in dir_entries(&events_dir)? {
        let name = entry.file_name().unwrap_or_default().to_string_lossy();
        if name.contains(".fork-") || name.contains(".torn-") {
            return Err(Error::Config(format!(
                "board has recovery artifact {name:?}; inspect it or pass `--force`"
            )));
        }
        reject_symlink_dir(&entry)?;
        if is_real_directory(&entry)? {
            for file in dir_entries(&entry)? {
                let fname = file.file_name().unwrap_or_default().to_string_lossy();
                if fname.contains(".fork-") || fname.contains(".torn-") {
                    return Err(Error::Config(format!(
                        "board has recovery artifact {fname:?}; inspect it or pass `--force`"
                    )));
                }
            }
        }
    }
    Ok(())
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
    for marker in [
        layout::BOARD_UNCERTAIN_PUSH,
        layout::BOARD_PUBLICATION_DIRTY,
    ] {
        let path = store_dir.join(marker);
        match std::fs::symlink_metadata(&path) {
            Ok(_) => return Ok(true),
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(IoError::at(&err, &path).into()),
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
