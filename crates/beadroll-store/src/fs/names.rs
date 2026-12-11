use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Path, PathBuf};

use beadroll_git::IoError;

use crate::error::Error;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EntryPresence {
    Present,
    Absent,
}

#[derive(Clone, Copy)]
enum ScanMode {
    Cached,
    Refresh,
}

enum EntryLookup {
    Present,
    Conflict(String),
    Absent,
}

struct DirNames {
    exact: HashSet<OsString>,
    folded: HashMap<String, String>,
}

impl DirNames {
    fn lookup(&self, expected: &str) -> EntryLookup {
        if self.exact.contains(OsStr::new(expected)) {
            return EntryLookup::Present;
        }
        let folded_key = expected.to_ascii_lowercase();
        if let Some(other) = self.folded.get(&folded_key) {
            return EntryLookup::Conflict(other.clone());
        }
        EntryLookup::Absent
    }
}

#[derive(Default)]
pub(crate) struct ExactEntryCache {
    dirs: HashMap<PathBuf, Option<DirNames>>,
    verified_dirs: HashSet<PathBuf>,
}

impl ExactEntryCache {
    pub(crate) fn check(&mut self, parent: &Path, expected: &str) -> Result<EntryPresence, Error> {
        self.check_with(parent, expected, target_exists)
    }

    pub(crate) fn check_directory(
        &mut self,
        parent: &Path,
        expected: &str,
    ) -> Result<EntryPresence, Error> {
        if self.check(parent, expected)? == EntryPresence::Absent {
            return Ok(EntryPresence::Absent);
        }
        let path = parent.join(expected);
        if self.verified_dirs.contains(&path) {
            return Ok(EntryPresence::Present);
        }
        let presence = check_real_directory(&path)?;
        if presence == EntryPresence::Present {
            self.verified_dirs.insert(path);
        }
        Ok(presence)
    }

    fn lookup_dir(
        &mut self,
        parent: &Path,
        expected: &str,
        mode: ScanMode,
    ) -> Result<EntryLookup, Error> {
        let should_load = match mode {
            ScanMode::Cached => !self.dirs.contains_key(parent),
            ScanMode::Refresh => true,
        };
        if should_load {
            let loaded = read_dir_names(parent)?;
            self.dirs.insert(parent.to_path_buf(), loaded);
        }
        Ok(match self.dirs.get(parent).and_then(Option::as_ref) {
            Some(dir) => dir.lookup(expected),
            None => EntryLookup::Absent,
        })
    }

    fn check_with(
        &mut self,
        parent: &Path,
        expected: &str,
        probe: impl FnMut(&Path) -> Result<bool, Error>,
    ) -> Result<EntryPresence, Error> {
        resolve_entry(
            parent,
            expected,
            |mode| self.lookup_dir(parent, expected, mode),
            probe,
        )
    }
}

fn resolve_entry(
    parent: &Path,
    expected: &str,
    mut scan: impl FnMut(ScanMode) -> Result<EntryLookup, Error>,
    mut probe: impl FnMut(&Path) -> Result<bool, Error>,
) -> Result<EntryPresence, Error> {
    match scan(ScanMode::Cached)? {
        EntryLookup::Present => Ok(EntryPresence::Present),
        EntryLookup::Conflict(other) => Err(case_conflict_error(parent, expected, &other)),
        EntryLookup::Absent => {
            let target = parent.join(expected);
            if !probe(&target)? {
                return Ok(EntryPresence::Absent);
            }
            match scan(ScanMode::Refresh)? {
                EntryLookup::Present => Ok(EntryPresence::Present),
                EntryLookup::Conflict(other) => Err(case_conflict_error(parent, expected, &other)),
                EntryLookup::Absent => {
                    if probe(&target)? {
                        Err(alias_error(parent, expected))
                    } else {
                        Ok(EntryPresence::Absent)
                    }
                }
            }
        }
    }
}

pub(super) fn symlink_directory_error(path: &Path) -> Error {
    Error::io_message(format!(
        "cannot use {}: directories must be real directories, not symbolic links; remove or \
         replace it and try again",
        path.display()
    ))
}

pub(super) fn not_directory_error(path: &Path) -> Error {
    Error::io_message(format!(
        "cannot use {}: expected a directory, not a file; move or remove it and try again",
        path.display()
    ))
}

pub(crate) fn check_real_directory(path: &Path) -> Result<EntryPresence, Error> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_dir() => Ok(EntryPresence::Present),
        Ok(meta) if meta.file_type().is_symlink() => Err(symlink_directory_error(path)),
        Ok(_) => Err(not_directory_error(path)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(EntryPresence::Absent),
        Err(error) => Err(IoError::at(&error, path).into()),
    }
}

pub(crate) fn reject_symlink_dir(path: &Path) -> Result<(), Error> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Err(symlink_directory_error(path)),
        Ok(_) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(IoError::at(&error, path).into()),
    }
}

pub(crate) fn is_real_directory(path: &Path) -> Result<bool, Error> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_dir() => Ok(true),
        Ok(meta) if meta.file_type().is_symlink() => Err(symlink_directory_error(path)),
        Ok(_) => Ok(false),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(IoError::at(&error, path).into()),
    }
}

pub(crate) fn check_exact_directory(parent: &Path, expected: &str) -> Result<EntryPresence, Error> {
    if check_exact_entry(parent, expected)? == EntryPresence::Absent {
        return Ok(EntryPresence::Absent);
    }
    check_real_directory(&parent.join(expected))
}

pub(crate) fn check_exact_entry(parent: &Path, expected: &str) -> Result<EntryPresence, Error> {
    check_exact_entry_with(parent, expected, target_exists)
}

fn check_exact_entry_with(
    parent: &Path,
    expected: &str,
    probe: impl FnMut(&Path) -> Result<bool, Error>,
) -> Result<EntryPresence, Error> {
    resolve_entry(
        parent,
        expected,
        |_| scan_dir_for_entry(parent, expected),
        probe,
    )
}

pub(crate) fn check_exact_leaf(parent: &Path, expected: &str) -> Result<EntryPresence, Error> {
    check_exact_leaf_with(parent, expected, target_exists)
}

fn check_exact_leaf_with(
    parent: &Path,
    expected: &str,
    mut probe: impl FnMut(&Path) -> Result<bool, Error>,
) -> Result<EntryPresence, Error> {
    let target = parent.join(expected);
    if !probe(&target)? {
        return Ok(EntryPresence::Absent);
    }
    check_exact_entry_with(parent, expected, probe)
}

fn target_exists(path: &Path) -> Result<bool, Error> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(IoError::at(&error, path).into()),
    }
}

fn scan_dir_for_entry(parent: &Path, expected: &str) -> Result<EntryLookup, Error> {
    let entries = match std::fs::read_dir(parent) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(EntryLookup::Absent),
        Err(error) => return Err(IoError::at(&error, parent).into()),
    };
    let expected_os = OsStr::new(expected);
    let mut conflict: Option<String> = None;
    for entry in entries {
        let entry = entry.map_err(|error| IoError::at(&error, parent))?;
        let name = entry.file_name();
        if name == expected_os {
            return Ok(EntryLookup::Present);
        }
        if let Some(text) = name.to_str()
            && text.eq_ignore_ascii_case(expected)
            && conflict.as_deref().is_none_or(|current| text < current)
        {
            conflict = Some(text.to_owned());
        }
    }
    Ok(match conflict {
        Some(other) => EntryLookup::Conflict(other),
        None => EntryLookup::Absent,
    })
}

fn read_dir_names(parent: &Path) -> Result<Option<DirNames>, Error> {
    let entries = match std::fs::read_dir(parent) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(IoError::at(&error, parent).into()),
    };
    let mut exact = HashSet::new();
    let mut folded: HashMap<String, String> = HashMap::new();
    for entry in entries {
        let entry = entry.map_err(|error| IoError::at(&error, parent))?;
        let name = entry.file_name();
        if let Some(text) = name.to_str() {
            let lower = text.to_ascii_lowercase();
            folded
                .entry(lower)
                .and_modify(|current| {
                    if text < current.as_str() {
                        text.clone_into(current);
                    }
                })
                .or_insert_with(|| text.to_owned());
        }
        exact.insert(name);
    }
    Ok(Some(DirNames { exact, folded }))
}

fn case_conflict_error(parent: &Path, expected: &str, other: &str) -> Error {
    Error::io_message(format!(
        "cannot use {}: {} already holds a case-conflicting entry {}; move or rename it and try \
         again",
        parent.join(expected).display(),
        parent.display(),
        other
    ))
}

fn alias_error(parent: &Path, expected: &str) -> Error {
    Error::io_message(format!(
        "cannot use {}: {} already holds an aliasing entry under another spelling; move or rename \
         it and try again",
        parent.join(expected).display(),
        parent.display()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_entry_cache_refreshes_when_expected_entry_or_parent_appears_concurrently() {
        let dir = tempfile::tempdir().unwrap();
        let mut cache = ExactEntryCache::default();
        assert_eq!(
            cache.check(dir.path(), "claims").unwrap(),
            EntryPresence::Absent
        );
        std::fs::create_dir(dir.path().join("claims")).unwrap();
        assert_eq!(
            cache.check(dir.path(), "claims").unwrap(),
            EntryPresence::Present
        );

        let missing_parent = dir.path().join("late-parent");
        assert_eq!(
            cache.check(&missing_parent, "claims").unwrap(),
            EntryPresence::Absent
        );
        std::fs::create_dir_all(missing_parent.join("claims")).unwrap();
        assert_eq!(
            cache.check(&missing_parent, "claims").unwrap(),
            EntryPresence::Present
        );
    }

    #[test]
    fn probe_errors_propagate_through_exact_entry_and_cache_instead_of_absent() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("0000aa01");
        std::fs::create_dir(&folder).unwrap();
        let target = folder.join("claims");
        let deny = |path: &Path| {
            Err(Error::Io(IoError::at(
                &io::Error::from(io::ErrorKind::PermissionDenied),
                path,
            )))
        };

        let err = check_exact_entry_with(&folder, "claims", deny).unwrap_err();
        assert!(
            matches!(&err, Error::Io(io) if io.path.as_ref() == Some(&target)),
            "{err}"
        );

        let mut cache = ExactEntryCache::default();
        let err = cache.check_with(&folder, "claims", deny).unwrap_err();
        assert!(
            matches!(&err, Error::Io(io) if io.path.as_ref() == Some(&target)),
            "{err}"
        );

        let mut calls = 0;
        let err = cache
            .check_with(&folder, "claims", |path| {
                calls += 1;
                if calls == 1 { Ok(true) } else { deny(path) }
            })
            .unwrap_err();
        assert_eq!(calls, 2);
        assert!(
            matches!(&err, Error::Io(io) if io.path.as_ref() == Some(&target)),
            "{err}"
        );

        let err = check_exact_leaf_with(&folder, "claims", deny).unwrap_err();
        assert!(
            matches!(&err, Error::Io(io) if io.path.as_ref() == Some(&target)),
            "{err}"
        );

        // Real OS non-NotFound error (ENOTDIR) propagates unconditionally, even as root.
        let regular_file = dir.path().join("not-a-dir");
        std::fs::write(&regular_file, b"").unwrap();
        let nested = regular_file.join("claims");
        let err = target_exists(&nested).unwrap_err();
        assert!(
            matches!(&err, Error::Io(io) if io.path.as_ref() == Some(&nested)),
            "{err}"
        );
        let err = check_exact_leaf(&regular_file, "claims").unwrap_err();
        assert!(
            matches!(&err, Error::Io(io) if io.path.as_ref() == Some(&nested)),
            "{err}"
        );
    }

    #[test]
    fn check_real_directory_and_cache_reject_symlinks_and_files() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let events = dir.path().join("events");
        std::fs::create_dir(&events).unwrap();

        let real = events.join("0000aa01");
        std::fs::create_dir(&real).unwrap();
        let live_link = events.join("0000bb02");
        symlink(outside.path(), &live_link).unwrap();
        let dangling_link = events.join("0000cc03");
        symlink(outside.path().join("missing"), &dangling_link).unwrap();
        let file = events.join("0000dd04");
        std::fs::write(&file, b"not a dir").unwrap();

        assert_eq!(
            check_exact_directory(&events, "0000aa01").unwrap(),
            EntryPresence::Present
        );
        assert_eq!(
            check_exact_directory(&events, "0000ee05").unwrap(),
            EntryPresence::Absent
        );
        for name in ["0000bb02", "0000cc03"] {
            let err = check_exact_directory(&events, name).unwrap_err();
            assert!(
                err.to_string().contains("not symbolic links"),
                "{name}: {err}"
            );
        }
        let err = check_exact_directory(&events, "0000dd04").unwrap_err();
        assert!(err.to_string().contains("expected a directory"), "{err}");

        let mut cache = ExactEntryCache::default();
        assert_eq!(
            cache.check_directory(&events, "0000aa01").unwrap(),
            EntryPresence::Present
        );
        assert_eq!(
            cache.check_directory(&events, "0000ee05").unwrap(),
            EntryPresence::Absent
        );
        for name in ["0000bb02", "0000cc03"] {
            let err = cache.check_directory(&events, name).unwrap_err();
            assert!(
                err.to_string().contains("not symbolic links"),
                "{name}: {err}"
            );
        }
        let err = cache.check_directory(&events, "0000dd04").unwrap_err();
        assert!(err.to_string().contains("expected a directory"), "{err}");
    }
}
