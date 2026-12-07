use std::collections::{HashMap, HashSet};
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use beadroll_core::id::is_replica_id;
use beadroll_core::published::is_attempt_file;

use crate::{
    LockState,
    error::Error,
    fs::{EntryPresence, check_exact_entry, dir_entries},
    journal::paths::{FileStamp, check_excluded_attempt, prune_unrelated},
    layout,
    memo::FileKey,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DirectoryKey {
    len: u64,
    device: u64,
    inode: u64,
    modified: (i64, i64),
    changed: (i64, i64),
    mode: u32,
}

impl DirectoryKey {
    fn of(path: &Path) -> Option<DirectoryKey> {
        let meta = std::fs::metadata(path).ok()?;
        meta.is_dir().then(|| DirectoryKey {
            len: meta.len(),
            device: meta.dev(),
            inode: meta.ino(),
            modified: (meta.mtime(), meta.mtime_nsec()),
            changed: (meta.ctime(), meta.ctime_nsec()),
            mode: meta.mode(),
        })
    }
}

pub(crate) type Keys = Arc<[Option<FileKey>]>;

pub(crate) type Stamp = Arc<[(PathBuf, Option<DirectoryKey>)]>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ListingMode {
    Cached,
    Afresh,
}

#[derive(Debug, PartialEq, Eq)]
enum DirectoryStability {
    Present(DirectoryKey),
    Absent,
    Unstable,
}

fn directory_stability(
    before: Option<DirectoryKey>,
    after: Option<DirectoryKey>,
    files: &[PathBuf],
) -> DirectoryStability {
    match (before, after) {
        (Some(before), Some(after)) if before == after => DirectoryStability::Present(before),
        (None, None) if files.is_empty() => DirectoryStability::Absent,
        _ => DirectoryStability::Unstable,
    }
}

#[derive(Debug, Default)]
pub(crate) struct Claims {
    directories: HashMap<PathBuf, (DirectoryKey, Arc<[PathBuf]>)>,
    stamp: Option<Stamp>,
    sources: Vec<Arc<[PathBuf]>>,
    absent: Arc<[PathBuf]>,
    files: Arc<[PathBuf]>,
    keys: Option<(Arc<[PathBuf]>, Keys)>,
    written: HashSet<PathBuf>,
    unrelated: HashMap<PathBuf, FileStamp>,
}

impl Claims {
    pub(crate) fn files(&mut self, events: &Path) -> Result<Arc<[PathBuf]>, Error> {
        self.list(events, ListingMode::Cached)
    }

    pub(crate) fn files_afresh(&mut self, events: &Path) -> Result<Arc<[PathBuf]>, Error> {
        // Bypass directory mtime caching: a coarse filesystem clock can keep the same mtime within one tick.
        self.list(events, ListingMode::Afresh)
    }

    fn list(&mut self, events: &Path, mode: ListingMode) -> Result<Arc<[PathBuf]>, Error> {
        let mut next_dirs = HashMap::new();
        let mut sources = Vec::new();
        let mut present = Vec::new();
        let mut unstable = false;
        for folder in dir_entries(events)? {
            let Some(replica) = folder.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            if is_replica_id(replica) && folder.is_dir() {
                let path = folder.join(layout::CLAIMS);
                let (files, stability) = match check_exact_entry(&folder, layout::CLAIMS)? {
                    EntryPresence::Absent => (Arc::clone(&self.absent), DirectoryStability::Absent),
                    EntryPresence::Present => {
                        let existing = match mode {
                            ListingMode::Cached => self.directories.get(&path),
                            ListingMode::Afresh => None,
                        };
                        read_directory(existing, &self.absent, &path, replica, &mut self.unrelated)?
                    }
                };
                match stability {
                    DirectoryStability::Present(key) => {
                        next_dirs.insert(path.clone(), (key, Arc::clone(&files)));
                    }
                    DirectoryStability::Absent => {}
                    DirectoryStability::Unstable => unstable = true,
                }
                sources.push(files);
                present.push(path);
            }
        }
        let stamp = (!unstable).then(|| {
            present
                .iter()
                .map(|path| {
                    let key = next_dirs.get(path).map(|(key, _)| key.clone());
                    (path.clone(), key)
                })
                .collect::<Vec<_>>()
                .into()
        });
        self.directories = next_dirs;
        self.stamp = stamp;
        if sources.len() != self.sources.len()
            || !sources
                .iter()
                .zip(&self.sources)
                .all(|(a, b)| Arc::ptr_eq(a, b))
        {
            self.files = sources
                .iter()
                .flat_map(|files| files.iter().cloned())
                .collect();
            self.sources = sources;
        }
        Ok(Arc::clone(&self.files))
    }

    pub(crate) fn stamp(&self) -> Option<Stamp> {
        self.stamp.clone()
    }

    pub(crate) fn keys(&mut self, files: &Arc<[PathBuf]>, lock: LockState) -> Keys {
        if lock == LockState::Unlocked {
            return files.iter().map(|file| FileKey::of(file)).collect();
        }
        if self.written.is_empty()
            && let Some((listed, keys)) = &self.keys
            && Arc::ptr_eq(listed, files)
        {
            return Arc::clone(keys);
        }
        let mut before = (self.keys.iter())
            .flat_map(|(listed, keys)| listed.iter().zip(keys.iter()))
            .peekable();
        let keys: Keys = (files.iter())
            .map(|file| {
                while before.next_if(|(path, _)| *path < file).is_some() {}
                match before.next_if(|(path, _)| *path == file) {
                    Some((_, key)) if !self.written.contains(file) => *key,
                    _ => FileKey::of(file),
                }
            })
            .collect();
        self.keys = Some((Arc::clone(files), Arc::clone(&keys)));
        self.written.clear();
        keys
    }

    pub(crate) fn has_exact_file(&self, claims_dir: &Path, target: &Path) -> bool {
        let Some((cached_key, files)) = self.directories.get(claims_dir) else {
            return false;
        };
        if DirectoryKey::of(claims_dir).as_ref() != Some(cached_key) {
            return false;
        }
        files
            .binary_search_by(|entry| entry.as_os_str().cmp(target.as_os_str()))
            .is_ok()
    }

    pub(crate) fn forget(&mut self, written: &Path) {
        self.directories.clear();
        self.stamp = None;
        self.sources.clear();
        self.files = Arc::from([]);
        if self
            .keys
            .as_ref()
            .is_some_and(|(listed, _)| !listed.is_empty())
        {
            self.written.insert(written.to_owned());
        }
    }

    #[cfg(test)]
    pub(crate) fn listed(&self) -> usize {
        self.directories.len()
    }

    #[cfg(test)]
    pub(crate) fn identities(&self) -> usize {
        self.keys.as_ref().map_or(0, |(listed, _)| {
            listed
                .iter()
                .filter(|file| !self.written.contains(*file))
                .count()
        })
    }

    #[cfg(test)]
    pub(crate) fn seed_same_tick(&mut self, path: &Path, files: Vec<PathBuf>) {
        if let Some(key) = DirectoryKey::of(path) {
            self.directories
                .insert(path.to_path_buf(), (key, files.into()));
        }
    }
}

fn read_directory(
    existing: Option<&(DirectoryKey, Arc<[PathBuf]>)>,
    absent: &Arc<[PathBuf]>,
    path: &Path,
    replica: &str,
    unrelated: &mut HashMap<PathBuf, FileStamp>,
) -> Result<(Arc<[PathBuf]>, DirectoryStability), Error> {
    let before = DirectoryKey::of(path);
    if let Some((key, files)) = existing
        && before.as_ref() == Some(key)
    {
        return Ok((Arc::clone(files), DirectoryStability::Present(key.clone())));
    }
    let entries = dir_entries(path)?;
    let mut accepted = Vec::new();
    let mut excluded = Vec::new();
    for file in &entries {
        if file
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(is_attempt_file)
        {
            accepted.push(file.clone());
        } else {
            excluded.push(file);
        }
    }
    prune_unrelated(unrelated, path, &excluded);
    for file in excluded {
        check_excluded_attempt(path, replica, file, &entries, unrelated)?;
    }
    let files: Arc<[PathBuf]> = accepted.into();
    let after = DirectoryKey::of(path);
    let stability = directory_stability(before, after, &files);
    let files = match stability {
        DirectoryStability::Absent => Arc::clone(absent),
        DirectoryStability::Present(_) | DirectoryStability::Unstable => files,
    };
    Ok((files, stability))
}

#[cfg(test)]
mod tests;
