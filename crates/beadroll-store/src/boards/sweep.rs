use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::path::Path;

use super::io::{is_hex16, remove_children_except};
use super::registry::{BoardRegistry, parse_store_dir_name};
use crate::failpoint::Failpoints;
use crate::fs::{LockedFile, OwnerLock, dir_entries, flush_parent};
use crate::layout;

fn retired_store_dir_name(name: &OsStr) -> Option<&str> {
    let orig = name.to_str()?.strip_prefix(layout::BOARD_RETIRED_PREFIX)?;
    parse_store_dir_name(orig).map(|_| orig)
}

fn is_generated_staging_name(name: &OsStr) -> bool {
    name.to_str()
        .and_then(|s| s.strip_prefix(layout::BOARD_TMP_PREFIX))
        .is_some_and(is_hex16)
}

fn live_dir_absent(boards_dir: &Path, orig: &str) -> bool {
    matches!(
        std::fs::symlink_metadata(boards_dir.join(orig)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound
    )
}

pub(super) fn has_retired_dirs(boards_dir: &Path) -> bool {
    let Ok(entries) = dir_entries(boards_dir) else {
        return false;
    };
    entries.into_iter().any(|path| {
        let Some(orig) = path.file_name().and_then(retired_store_dir_name) else {
            return false;
        };
        matches!(std::fs::symlink_metadata(&path), Ok(meta) if meta.file_type().is_dir())
            && live_dir_absent(boards_dir, orig)
    })
}

pub(super) fn sweep_retired_dirs(boards_dir: &Path, failpoints: &Failpoints) {
    let Ok(entries) = dir_entries(boards_dir) else {
        return;
    };
    let mut retired_paths = Vec::new();
    let mut retired_dirs = BTreeSet::new();
    for path in entries {
        let Some(orig) = path.file_name().and_then(retired_store_dir_name) else {
            continue;
        };
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.file_type().is_dir() {
            continue;
        }
        // Only reconcile or delete a retired marker when its live directory is provably absent.
        if !live_dir_absent(boards_dir, orig) {
            continue;
        }
        retired_dirs.insert(orig.to_owned());
        retired_paths.push(path);
    }
    if retired_paths.is_empty() {
        return;
    }

    // Reconcile registry.json and durably flush boards_dir BEFORE deleting retired directories so
    // a crash or failed flush never strands an alias pointing at a deleted store.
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
        // Ensure any previously unflushed registry.json rename is durable before deleting markers.
        return flush_parent(&boards_dir.join(layout::BOARD_REGISTRY), failpoints).is_ok();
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
        Ok(committed) => committed.flush(failpoints).is_ok(),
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
        if !path.file_name().is_some_and(is_generated_staging_name) {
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
                // Non-recursive: StagedBoardDir::drop removes all siblings BEFORE unlinking
                // `.owner.lock`, so only an empty dir is safe to clean without owning the lock.
                if std::fs::remove_dir(&path).is_ok() {
                    removed_any = true;
                }
            }
        }
    }
    if removed_any {
        let _ = flush_parent(&boards_dir.join(layout::BOARD_REGISTRY), failpoints);
    }
}
