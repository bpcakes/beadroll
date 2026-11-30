//! Accepted attempt names reused within a command's locked phase, and each file's identity taken
//! once in it. Directory metadata vouches only for the names: each file is still stat-ed before its
//! contents or projection are trusted, once a locked phase (roll-lqjj.30), and every time outside
//! the lock.

use std::collections::{HashMap, HashSet};
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::{
    LockState,
    error::Error,
    fs::{dir_entries, has_suffix},
    layout,
    memo::FileKey,
};

/// A directory's identity and entry-change times. An in-place file rewrite need not change any
/// of these, so this key must never vouch for the files' bytes.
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

/// Each file's identity, in the order of a listing; `None` where it could not be had.
pub(crate) type Keys = Arc<[Option<FileKey>]>;

/// The identity each claims directory had when its names were listed, by path, in the order of
/// the listing (`None`: it was not there). A file that is added, removed or renamed over changes
/// its directory's, whatever wrote it, which is how a reader that took a listing earlier in a
/// locked phase tells that a file of it was written since (roll-lqjj.37).
pub(crate) type Stamp = Arc<[(PathBuf, Option<DirectoryKey>)]>;

/// Whether a listing may reuse cached directory entries whose metadata did not change.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ListingMode {
    Cached,
    Afresh,
}

/// Stability classification of a single `claims/` directory read between two metadata checks.
#[derive(Debug, PartialEq, Eq)]
enum DirectoryStability {
    /// Directory existed before and after enumeration with the same metadata.
    Present(DirectoryKey),
    /// Directory was absent before and after enumeration and yielded no entries.
    Absent,
    /// Directory appeared, disappeared, or changed metadata while enumerated.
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

/// The accepted attempt directories observed in one workspace. Missing or unreadable metadata
/// never authorizes reuse. The combined listing shares its paths across callers until a
/// directory changes, and each directory is read again only when its own identity changes.
#[derive(Debug, Default)]
pub(crate) struct Claims {
    directories: HashMap<PathBuf, (DirectoryKey, Arc<[PathBuf]>)>,
    /// The identity each claims directory had at the last completed listing, `None` before any
    /// listing, after [`Claims::forget`], or when a directory changed while enumerated.
    stamp: Option<Stamp>,
    sources: Vec<Arc<[PathBuf]>>,
    /// The names of a directory that is not there: one listing for all of them and for every
    /// call, so that the combined listing, which is kept while its sources are the same
    /// listings, is not made again for want of one (roll-lqjj.47).
    absent: Arc<[PathBuf]>,
    files: Arc<[PathBuf]>,
    /// Each file's identity as it was stat-ed in this phase, by the listing it was taken for, kept
    /// only while the store lock is held: no other bead process writes then, and a file bead
    /// writes itself is forgotten.
    keys: Option<(Arc<[PathBuf]>, Keys)>,
    /// Files written since identities were cached.
    written: HashSet<PathBuf>,
}

impl Claims {
    pub(crate) fn files(&mut self, events: &Path) -> Result<Arc<[PathBuf]>, Error> {
        self.list(events, ListingMode::Cached)
    }

    /// [`Claims::files`], every directory read again whatever its identity says: a directory that
    /// gains a file within one tick of an earlier listing keeps its identity (X13).
    pub(crate) fn files_afresh(&mut self, events: &Path) -> Result<Arc<[PathBuf]>, Error> {
        self.list(events, ListingMode::Afresh)
    }

    fn list(&mut self, events: &Path, mode: ListingMode) -> Result<Arc<[PathBuf]>, Error> {
        let mut next_dirs = HashMap::new();
        let mut sources = Vec::new();
        let mut present = Vec::new();
        let mut unstable = false;
        // Machine directories are few, and their type can change without changing events/.
        // Stage into local state so an error midway leaves the previous cache intact.
        for folder in dir_entries(events)? {
            if folder.is_dir() {
                let path = folder.join(layout::CLAIMS);
                let existing = match mode {
                    ListingMode::Cached => self.directories.get(&path),
                    ListingMode::Afresh => None,
                };
                let (files, stability) = read_directory(existing, &self.absent, &path)?;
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

    /// The identity each claims directory had when the names last listed were ([`Stamp`]); `None`
    /// before a listing, after [`Claims::forget`], or when one changed while it was listed.
    pub(crate) fn stamp(&self) -> Option<Stamp> {
        self.stamp.clone()
    }

    /// The identity of each of `files` ([`FileKey::of`]): with the store lock held (`lock`), the
    /// one this phase took, each file stat-ed once; else each stat-ed now. Identities are kept by
    /// the listing they were taken for, and carried over to a new one file by file, since both are
    /// in the order of their paths.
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

    /// Forgets the names listed, the stamp, and the identity of `written`, a file bead has just
    /// written: the other files keep theirs.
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

    /// How many directories' names are kept: what a write into one must forget.
    #[cfg(test)]
    pub(crate) fn listed(&self) -> usize {
        self.directories.len()
    }

    /// How many files' identities are kept, less those bead wrote since.
    #[cfg(test)]
    pub(crate) fn identities(&self) -> usize {
        self.keys.as_ref().map_or(0, |(listed, _)| {
            listed
                .iter()
                .filter(|file| !self.written.contains(*file))
                .count()
        })
    }

    /// The names of the directory at `path` as a listing taken before a file was added would hold
    /// them, under the identity the directory has now: what a kernel that stamps a directory from a
    /// coarse clock keeps when a file is added within the tick of its last change (X13).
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
) -> Result<(Arc<[PathBuf]>, DirectoryStability), Error> {
    let before = DirectoryKey::of(path);
    if let Some((key, files)) = existing
        && before.as_ref() == Some(key)
    {
        return Ok((Arc::clone(files), DirectoryStability::Present(key.clone())));
    }
    let files: Arc<[PathBuf]> = dir_entries(path)?
        .into_iter()
        .filter(|file| has_suffix(file, ".json"))
        .collect();
    // A directory changed or created during enumeration is still the listing readdir gave us, but
    // cannot be remembered or stamped as stably present or absent.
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
