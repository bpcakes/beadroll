use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

use super::io::remove_children_except;
use super::registry::{BoardRegistry, parse_store_dir_name};
use crate::failpoint::Failpoints;
use crate::fs::{LockedFile, OwnerLock, dir_entries, flush_parent};
use crate::layout;

pub(super) fn sweep_retired_dirs(boards_dir: &Path, failpoints: &Failpoints) {
    let Ok(entries) = dir_entries(boards_dir) else {
        return;
    };
    let mut retired_paths = Vec::new();
    let mut retired_dirs = BTreeSet::new();
    for path in entries {
        let Some(name) = path.file_name() else {
            continue;
        };
        if !name
            .as_bytes()
            .starts_with(layout::BOARD_RETIRED_PREFIX.as_bytes())
        {
            continue;
        }
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.file_type().is_dir() {
            continue;
        }
        if let Some(orig) = name
            .to_str()
            .and_then(|s| s.strip_prefix(layout::BOARD_RETIRED_PREFIX))
            && parse_store_dir_name(orig).is_some()
        {
            retired_dirs.insert(orig.to_owned());
        }
        retired_paths.push(path);
    }
    if retired_paths.is_empty() {
        return;
    }

    // Reconcile registry.json before deleting retired directories so a crash between rename and
    // registry update never strands an alias or default pointing at a deleted store.
    if !reconcile_retired_registry(boards_dir, &retired_dirs, failpoints) {
        return;
    }

    let mut removed_any = false;
    for path in retired_paths {
        if std::fs::remove_dir_all(&path).is_ok() {
            removed_any = true;
        }
    }
    if removed_any {
        let _ = flush_parent(&boards_dir.join(layout::BOARD_REGISTRY), failpoints);
    }
}

fn reconcile_retired_registry(
    boards_dir: &Path,
    retired_dirs: &BTreeSet<String>,
    failpoints: &Failpoints,
) -> bool {
    if retired_dirs.is_empty() {
        return true;
    }
    let Ok(mut registry) = BoardRegistry::read(boards_dir) else {
        return false;
    };
    let stale_aliases: Vec<String> = registry
        .boards
        .iter()
        .filter(|(_, entry)| retired_dirs.contains(&entry.dir))
        .map(|(alias, _)| alias.clone())
        .collect();
    if stale_aliases.is_empty() {
        return true;
    }
    for alias in &stale_aliases {
        registry.boards.remove(alias);
        if registry.default.as_deref() == Some(alias.as_str()) {
            registry.default = None;
        }
    }
    match registry
        .prepare_write(boards_dir, failpoints)
        .and_then(|prepared| prepared.commit_rename(failpoints))
    {
        Ok(committed) => {
            let _ = committed.flush(failpoints);
            true
        }
        Err(_) => false,
    }
}

pub(super) fn sweep_abandoned_staging_dirs(boards_dir: &Path, failpoints: &Failpoints) {
    let Ok(entries) = dir_entries(boards_dir) else {
        return;
    };
    let mut removed_any = false;
    let owner_name = OsStr::new(layout::BOARD_OWNER_LOCK);
    for path in entries {
        let Some(name) = path.file_name() else {
            continue;
        };
        if !name
            .as_bytes()
            .starts_with(layout::BOARD_TMP_PREFIX.as_bytes())
        {
            continue;
        }
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.file_type().is_dir() {
            continue;
        }
        let owner_lock = path.join(owner_name);
        match LockedFile::try_open_existing(&owner_lock) {
            Ok(OwnerLock::Busy) | Err(_) => continue,
            Ok(OwnerLock::Acquired(guard)) => {
                remove_children_except(&path, owner_name);
                let _ = std::fs::remove_file(&owner_lock);
                if std::fs::remove_dir(&path).is_ok() {
                    removed_any = true;
                }
                drop(guard);
            }
            Ok(OwnerLock::Missing) => {
                // Best-effort: tolerate concurrent Drop finishing unlink(.owner.lock) -> rmdir.
                if std::fs::remove_dir_all(&path).is_ok() {
                    removed_any = true;
                }
            }
        }
    }
    if removed_any {
        let _ = flush_parent(&boards_dir.join(layout::BOARD_REGISTRY), failpoints);
    }
}
