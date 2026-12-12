use std::collections::{HashMap, HashSet};
use std::io;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use beadroll_core::id::ReplicaId;
use beadroll_core::published::is_attempt_file;
use beadroll_git::IoError;

use crate::{
    LockState,
    error::Error,
    fs::{EntryPresence, check_exact_entry, dir_entries, is_real_directory, reject_symlink_dir},
    journal::paths::{
        UnrelatedFiles, check_excluded_attempt, is_excluded_attempt_name, symlink_attempt_error,
    },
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

#[derive(Clone, Debug, PartialEq, Eq)]
struct CachedDirectory {
    key: DirectoryKey,
    files: Arc<[PathBuf]>,
    excluded_json: Arc<[PathBuf]>,
}

#[derive(Debug, Default)]
pub(crate) struct Claims {
    directories: HashMap<PathBuf, CachedDirectory>,
    stamp: Option<Stamp>,
    sources: Vec<Arc<[PathBuf]>>,
    absent: Arc<[PathBuf]>,
    files: Arc<[PathBuf]>,
    keys: Option<(Arc<[PathBuf]>, Keys)>,
    written: HashSet<PathBuf>,
    unrelated: UnrelatedFiles,
}

impl Claims {
    #[cfg(test)]
    pub(crate) fn files(&mut self, events: &Path) -> Result<Arc<[PathBuf]>, Error> {
        self.files_at(events, 0)
    }

    pub(crate) fn files_at(
        &mut self,
        events: &Path,
        now_ns: i128,
    ) -> Result<Arc<[PathBuf]>, Error> {
        self.list(events, ListingMode::Cached, now_ns)
    }

    #[cfg(test)]
    pub(crate) fn files_afresh(&mut self, events: &Path) -> Result<Arc<[PathBuf]>, Error> {
        self.files_afresh_at(events, 0)
    }

    pub(crate) fn files_afresh_at(
        &mut self,
        events: &Path,
        now_ns: i128,
    ) -> Result<Arc<[PathBuf]>, Error> {
        // Bypass directory mtime caching: a coarse filesystem clock can keep the same mtime within one tick.
        self.list(events, ListingMode::Afresh, now_ns)
    }

    fn list(
        &mut self,
        events: &Path,
        mode: ListingMode,
        now_ns: i128,
    ) -> Result<Arc<[PathBuf]>, Error> {
        reject_symlink_dir(events)?;
        let mut next_dirs = HashMap::new();
        let mut sources = Vec::new();
        let mut present = Vec::new();
        let mut unstable = false;
        for folder in dir_entries(events)? {
            let Some(replica) = folder
                .file_name()
                .and_then(|name| ReplicaId::from_bytes(name.as_encoded_bytes()))
            else {
                continue;
            };
            if is_real_directory(&folder)? {
                let path = folder.join(layout::CLAIMS);
                let DirectoryRead {
                    files,
                    excluded_json,
                    stability,
                } = match check_exact_entry(&folder, layout::CLAIMS)? {
                    EntryPresence::Absent => DirectoryRead {
                        files: Arc::clone(&self.absent),
                        excluded_json: Arc::clone(&self.absent),
                        stability: DirectoryStability::Absent,
                    },
                    EntryPresence::Present => {
                        reject_symlink_dir(&path)?;
                        let existing = match mode {
                            ListingMode::Cached => self.directories.get(&path),
                            ListingMode::Afresh => None,
                        };
                        read_directory(
                            existing,
                            &self.absent,
                            &path,
                            replica,
                            now_ns,
                            &mut self.unrelated,
                        )?
                    }
                };
                match stability {
                    DirectoryStability::Present(key) => {
                        next_dirs.insert(
                            path.clone(),
                            CachedDirectory {
                                key,
                                files: Arc::clone(&files),
                                excluded_json,
                            },
                        );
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
                    let key = next_dirs.get(path).map(|entry| entry.key.clone());
                    (path.clone(), key)
                })
                .collect::<Vec<_>>()
                .into()
        });
        self.unrelated.retain_dirs(&present);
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
        let Some(cached) = self.directories.get(claims_dir) else {
            return false;
        };
        if DirectoryKey::of(claims_dir).as_ref() != Some(&cached.key) {
            return false;
        }
        cached
            .files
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
            self.directories.insert(
                path.to_path_buf(),
                CachedDirectory {
                    key,
                    files: files.into(),
                    excluded_json: Arc::clone(&self.absent),
                },
            );
        }
    }
}

struct DirectoryRead {
    files: Arc<[PathBuf]>,
    excluded_json: Arc<[PathBuf]>,
    stability: DirectoryStability,
}

fn read_directory(
    existing: Option<&CachedDirectory>,
    absent: &Arc<[PathBuf]>,
    path: &Path,
    replica: ReplicaId,
    now_ns: i128,
    unrelated: &mut UnrelatedFiles,
) -> Result<DirectoryRead, Error> {
    let before = DirectoryKey::of(path);
    if let Some(cached) = existing
        && before.as_ref() == Some(&cached.key)
    {
        for file in cached.excluded_json.iter() {
            check_excluded_attempt(path, replica, file, now_ns, unrelated)?;
        }
        return Ok(DirectoryRead {
            files: Arc::clone(&cached.files),
            excluded_json: Arc::clone(&cached.excluded_json),
            stability: DirectoryStability::Present(cached.key.clone()),
        });
    }
    let mut accepted = Vec::new();
    let mut excluded_json = Vec::new();
    match std::fs::read_dir(path) {
        Ok(entries) => {
            for entry in entries {
                let entry = entry.map_err(|error| Error::Io(IoError::at(&error, path)))?;
                let file = entry.path();
                if entry.file_name().to_str().is_some_and(is_attempt_file) {
                    match entry.file_type() {
                        Ok(kind) if kind.is_symlink() => return Err(symlink_attempt_error(&file)),
                        Ok(_) => accepted.push(file),
                        Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                        Err(error) => return Err(IoError::at(&error, &file).into()),
                    }
                } else if is_excluded_attempt_name(&file) {
                    excluded_json.push(file);
                }
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(IoError::at(&error, path).into()),
    }
    accepted.sort_unstable_by(|a, b| a.as_os_str().cmp(b.as_os_str()));
    excluded_json.sort_unstable_by(|a, b| a.as_os_str().cmp(b.as_os_str()));
    let excluded_refs: Vec<&PathBuf> = excluded_json.iter().collect();
    unrelated.prune_dir(path, &excluded_refs);
    for file in &excluded_json {
        check_excluded_attempt(path, replica, file, now_ns, unrelated)?;
    }
    let files: Arc<[PathBuf]> = accepted.into();
    let excluded: Arc<[PathBuf]> = if excluded_json.is_empty() {
        Arc::clone(absent)
    } else {
        excluded_json.into()
    };
    let after = DirectoryKey::of(path);
    let stability = directory_stability(before, after, &files);
    let files = match stability {
        DirectoryStability::Absent => Arc::clone(absent),
        DirectoryStability::Present(_) | DirectoryStability::Unstable => files,
    };
    Ok(DirectoryRead {
        files,
        excluded_json: excluded,
        stability,
    })
}

#[cfg(test)]
mod tests;
