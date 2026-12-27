//! How large a tree may be for its readers to still accept its listing.

use std::collections::BTreeMap;

use beadroll_core::journal::JournalOrder;
use beadroll_core::published::MANIFEST;
use beadroll_git::{MAX_TREE_RAW_BYTES, Oid, RootEntry};
use beadroll_store::layout;

use super::Folders;
use crate::error::Error;

#[cfg(test)]
pub(super) fn published_tree_size(
    blobs: &BTreeMap<String, Oid>,
    folders: &Folders<'_>,
) -> Option<(usize, usize)> {
    published_tree_size_with_extras(blobs, folders, &[])
}

fn published_tree_size_with_extras(
    blobs: &BTreeMap<String, Oid>,
    folders: &Folders<'_>,
    extras: &[RootEntry],
) -> Option<(usize, usize)> {
    // Top-level entries: "events/" directory + "manifest.json" blob.
    let mut entries = 2usize;
    let mut path_bytes = (layout::EVENTS.len() + 1) + MANIFEST.len();
    for (replica, groups) in folders {
        entries = entries.checked_add(1)?;
        let replica_dir_bytes = layout::EVENTS
            .len()
            .checked_add(1)?
            .checked_add(replica.as_str().len())?
            .checked_add(1)?;
        path_bytes = path_bytes.checked_add(replica_dir_bytes)?;
        if groups.contains_key(&JournalOrder::Attempt) {
            entries = entries.checked_add(1)?;
            let claims_dir_bytes = replica_dir_bytes
                .checked_add(layout::CLAIMS.len())?
                .checked_add(1)?;
            path_bytes = path_bytes.checked_add(claims_dir_bytes)?;
        }
    }
    for path in blobs.keys() {
        entries = entries.checked_add(1)?;
        path_bytes = path_bytes.checked_add(path.len())?;
    }
    for extra in extras {
        entries = entries.checked_add(extra.walked_entries)?;
        path_bytes = path_bytes.checked_add(extra.walked_path_bytes)?;
    }
    Some((entries, path_bytes))
}

pub(super) fn check_publish_tree_budget(
    blobs: &BTreeMap<String, Oid>,
    folders: &Folders<'_>,
    max_entries: usize,
    max_path_bytes: usize,
) -> Result<(), Error> {
    let over_budget = match published_tree_size_with_extras(blobs, folders, &[]) {
        Some((entries, path_bytes)) => entries > max_entries || path_bytes > max_path_bytes,
        None => true,
    };
    if over_budget {
        return Err(Error::Validation(format!(
            "refusing to publish: the journal tree exceeds the maximum tree listing size \
             ({max_entries} entries or {max_path_bytes} path bytes) that bead readers accept"
        )));
    }
    Ok(())
}

fn raw_tree_entry_bytes(mode_len: usize, name_len: usize, hash_bytes: usize) -> Option<usize> {
    mode_len
        .checked_add(1)?
        .checked_add(name_len)?
        .checked_add(1)?
        .checked_add(hash_bytes)
}

fn octal_mode_len(mut mode: u32) -> usize {
    if mode == 0 {
        return 1;
    }
    let mut digits = 0usize;
    while mode > 0 {
        digits += 1;
        mode >>= 3;
    }
    digits
}

fn published_tree_raw_bytes(
    blobs: &BTreeMap<String, Oid>,
    folders: &Folders<'_>,
    extras: &[RootEntry],
) -> Option<usize> {
    let hash_bytes = blobs
        .values()
        .next()
        .or_else(|| extras.first().map(|e| &e.oid))
        .map_or(20, |oid| oid.format().raw_len());
    let mut raw = raw_tree_entry_bytes(5, layout::EVENTS.len(), hash_bytes)?
        .checked_add(raw_tree_entry_bytes(6, MANIFEST.len(), hash_bytes)?)?;
    for extra in extras {
        raw = raw
            .checked_add(raw_tree_entry_bytes(
                octal_mode_len(extra.mode),
                extra.name.len(),
                hash_bytes,
            )?)?
            .checked_add(extra.walked_raw_bytes)?;
    }
    for (replica, groups) in folders {
        raw = raw.checked_add(raw_tree_entry_bytes(5, replica.as_str().len(), hash_bytes)?)?;
        if groups.contains_key(&JournalOrder::Attempt) {
            raw = raw.checked_add(raw_tree_entry_bytes(5, layout::CLAIMS.len(), hash_bytes)?)?;
        }
        for entries in groups.values() {
            for (name, _) in entries {
                raw = raw.checked_add(raw_tree_entry_bytes(6, name.len(), hash_bytes)?)?;
            }
        }
    }
    Some(raw)
}

pub(crate) fn check_publish_tree_budget_with_extras(
    blobs: &BTreeMap<String, Oid>,
    folders: &Folders<'_>,
    extras: &[RootEntry],
    max_entries: usize,
    max_path_bytes: usize,
) -> Result<(), Error> {
    let over_budget = match (
        published_tree_size_with_extras(blobs, folders, extras),
        published_tree_raw_bytes(blobs, folders, extras),
    ) {
        (Some((entries, path_bytes)), Some(raw_bytes)) => {
            entries > max_entries || path_bytes > max_path_bytes || raw_bytes > MAX_TREE_RAW_BYTES
        }
        _ => true,
    };
    if over_budget {
        return Err(Error::Validation(format!(
            "refusing to publish: the journal tree exceeds the maximum tree listing size \
             ({max_entries} entries, {max_path_bytes} path bytes, or {MAX_TREE_RAW_BYTES} raw \
             tree bytes) that bead readers accept"
        )));
    }
    Ok(())
}
