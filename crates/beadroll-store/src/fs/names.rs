use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Path, PathBuf};

use beadroll_git::IoError;

use crate::error::Error;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EntryPresence {
    Present,
    Absent,
}

enum Lookup<'a> {
    Present,
    Conflict(&'a str),
    Absent,
}

enum ScanOutcome {
    Present,
    Conflict(String),
    Absent,
}

struct DirNames {
    exact: HashSet<OsString>,
    folded: HashMap<String, String>,
}

impl DirNames {
    fn lookup(&self, expected: &str) -> Lookup<'_> {
        if self.exact.contains(OsStr::new(expected)) {
            return Lookup::Present;
        }
        let folded_key = expected.to_ascii_lowercase();
        if let Some(other) = self.folded.get(&folded_key) {
            return Lookup::Conflict(other.as_str());
        }
        Lookup::Absent
    }
}

#[derive(Default)]
pub struct ExactEntryCache {
    dirs: HashMap<PathBuf, Option<DirNames>>,
}

impl ExactEntryCache {
    pub fn check(&mut self, parent: &Path, expected: &str) -> Result<EntryPresence, Error> {
        if !self.dirs.contains_key(parent) {
            let loaded = read_dir_names(parent)?;
            self.dirs.insert(parent.to_path_buf(), loaded);
        }
        let Some(dir) = self.dirs.get(parent).and_then(Option::as_ref) else {
            return Ok(EntryPresence::Absent);
        };
        match dir.lookup(expected) {
            Lookup::Present => Ok(EntryPresence::Present),
            Lookup::Conflict(other) => Err(case_conflict_error(parent, expected, other)),
            Lookup::Absent => {
                if std::fs::symlink_metadata(parent.join(expected)).is_err() {
                    return Ok(EntryPresence::Absent);
                }
                let refreshed = read_dir_names(parent)?;
                self.dirs.insert(parent.to_path_buf(), refreshed);
                let Some(dir) = self.dirs.get(parent).and_then(Option::as_ref) else {
                    return Ok(EntryPresence::Absent);
                };
                match dir.lookup(expected) {
                    Lookup::Present => Ok(EntryPresence::Present),
                    Lookup::Conflict(other) => Err(case_conflict_error(parent, expected, other)),
                    Lookup::Absent => {
                        if std::fs::symlink_metadata(parent.join(expected)).is_ok() {
                            Err(alias_error(parent, expected))
                        } else {
                            Ok(EntryPresence::Absent)
                        }
                    }
                }
            }
        }
    }
}

pub fn check_exact_entry(parent: &Path, expected: &str) -> Result<EntryPresence, Error> {
    match scan_dir_for_entry(parent, expected)? {
        ScanOutcome::Present => Ok(EntryPresence::Present),
        ScanOutcome::Conflict(other) => Err(case_conflict_error(parent, expected, &other)),
        ScanOutcome::Absent => {
            if std::fs::symlink_metadata(parent.join(expected)).is_err() {
                return Ok(EntryPresence::Absent);
            }
            match scan_dir_for_entry(parent, expected)? {
                ScanOutcome::Present => Ok(EntryPresence::Present),
                ScanOutcome::Conflict(other) => Err(case_conflict_error(parent, expected, &other)),
                ScanOutcome::Absent => {
                    if std::fs::symlink_metadata(parent.join(expected)).is_ok() {
                        Err(alias_error(parent, expected))
                    } else {
                        Ok(EntryPresence::Absent)
                    }
                }
            }
        }
    }
}

pub fn check_exact_leaf(parent: &Path, expected: &str) -> Result<EntryPresence, Error> {
    let target = parent.join(expected);
    match std::fs::symlink_metadata(&target) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(EntryPresence::Absent),
        Err(error) => Err(IoError::at(&error, &target).into()),
        Ok(_) => check_exact_entry(parent, expected),
    }
}

fn scan_dir_for_entry(parent: &Path, expected: &str) -> Result<ScanOutcome, Error> {
    let entries = match std::fs::read_dir(parent) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(ScanOutcome::Absent),
        Err(error) => return Err(IoError::at(&error, parent).into()),
    };
    let expected_os = OsStr::new(expected);
    let mut conflict: Option<String> = None;
    for entry in entries {
        let entry = entry.map_err(|error| IoError::at(&error, parent))?;
        let name = entry.file_name();
        if name == expected_os {
            return Ok(ScanOutcome::Present);
        }
        if let Some(text) = name.to_str()
            && text.eq_ignore_ascii_case(expected)
            && conflict.as_deref().is_none_or(|current| text < current)
        {
            conflict = Some(text.to_owned());
        }
    }
    Ok(match conflict {
        Some(other) => ScanOutcome::Conflict(other),
        None => ScanOutcome::Absent,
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
    fn exact_entry_cache_refreshes_when_expected_entry_appears_concurrently() {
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
    }
}
