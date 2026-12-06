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

struct DirNames {
    exact: HashSet<OsString>,
    folded: HashMap<String, String>,
}

impl DirNames {
    fn check(&self, parent: &Path, expected: &str) -> Result<EntryPresence, Error> {
        if self.exact.contains(OsStr::new(expected)) {
            return Ok(EntryPresence::Present);
        }
        let folded_key = expected.to_ascii_lowercase();
        if let Some(other) = self.folded.get(&folded_key) {
            return Err(Error::io_message(format!(
                "cannot use {}: {} already holds a case-conflicting entry {}; move or rename it \
                 and try again",
                parent.join(expected).display(),
                parent.display(),
                other
            )));
        }
        if std::fs::symlink_metadata(parent.join(expected)).is_ok() {
            return Err(Error::io_message(format!(
                "cannot use {}: {} already holds an aliasing entry under another spelling; move \
                 or rename it and try again",
                parent.join(expected).display(),
                parent.display()
            )));
        }
        Ok(EntryPresence::Absent)
    }
}

#[derive(Default)]
pub struct ExactEntryCache {
    dirs: HashMap<PathBuf, Option<DirNames>>,
}

impl ExactEntryCache {
    pub fn check(&mut self, parent: &Path, expected: &str) -> Result<EntryPresence, Error> {
        let dir = match self.dirs.get(parent) {
            Some(cached) => cached.as_ref(),
            None => {
                let loaded = read_dir_names(parent)?;
                self.dirs.insert(parent.to_path_buf(), loaded);
                self.dirs.get(parent).and_then(Option::as_ref)
            }
        };
        let Some(dir) = dir else {
            return Ok(EntryPresence::Absent);
        };
        dir.check(parent, expected)
    }
}

pub fn check_exact_entry(parent: &Path, expected: &str) -> Result<EntryPresence, Error> {
    let Some(dir) = read_dir_names(parent)? else {
        return Ok(EntryPresence::Absent);
    };
    dir.check(parent, expected)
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
