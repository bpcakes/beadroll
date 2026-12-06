use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

use beadroll_core::published::{JournalKind, journal_file};
use beadroll_git::IoError;
use beadroll_store::layout;

use crate::error::Error;

#[derive(Clone, Copy, PartialEq, Eq)]
enum EntryPresence {
    Present,
    Absent,
}

struct DirNames {
    exact: HashSet<OsString>,
    folded: HashMap<String, String>,
}

#[derive(Default)]
pub(super) struct CaseChecked {
    dirs: HashMap<PathBuf, Option<DirNames>>,
}

impl CaseChecked {
    pub(super) fn check_listing(
        &mut self,
        events_dir: &Path,
        listing: &[(Vec<u8>, String)],
    ) -> Result<(), Error> {
        for (path, _) in listing {
            let Ok(path) = std::str::from_utf8(path) else {
                continue;
            };
            let Some((machine, kind)) = journal_file(path) else {
                continue;
            };
            if self.check(events_dir, machine)? == EntryPresence::Absent {
                continue;
            }
            let machine_dir = events_dir.join(machine);
            match kind {
                JournalKind::Segment => {
                    if let Some(file) = path.rsplit('/').next() {
                        let _ = self.check(&machine_dir, file)?;
                    }
                }
                JournalKind::Attempt => {
                    if self.check(&machine_dir, layout::CLAIMS)? == EntryPresence::Present
                        && let Some(file) = path.rsplit('/').next()
                    {
                        let _ = self.check(&machine_dir.join(layout::CLAIMS), file)?;
                    }
                }
            }
        }
        Ok(())
    }

    fn check(&mut self, parent: &Path, expected: &str) -> Result<EntryPresence, Error> {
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
        if let Some(other) = dir.folded.get(expected) {
            return Err(Error::Store(beadroll_store::Error::io_message(format!(
                "cannot merge into {}: {} already holds a case-conflicting entry {}; move or \
                 rename it and run `bead sync` again",
                parent.join(expected).display(),
                parent.display(),
                other
            ))));
        }
        if dir.exact.contains(OsStr::new(expected)) {
            return Ok(EntryPresence::Present);
        }
        if std::fs::symlink_metadata(parent.join(expected)).is_ok() {
            return Err(Error::Store(beadroll_store::Error::io_message(format!(
                "cannot merge into {}: {} already holds an aliasing entry under another spelling; \
                 move or rename it and run `bead sync` again",
                parent.join(expected).display(),
                parent.display()
            ))));
        }
        Ok(EntryPresence::Absent)
    }
}

fn read_dir_names(parent: &Path) -> Result<Option<DirNames>, Error> {
    let entries = match std::fs::read_dir(parent) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(IoError::at(&error, parent).into()),
    };
    let mut exact = HashSet::new();
    let mut folded: HashMap<String, String> = HashMap::new();
    for entry in entries {
        let entry = entry.map_err(|error| IoError::at(&error, parent))?;
        let name = entry.file_name();
        if let Some(text) = name.to_str() {
            let lower = text.to_ascii_lowercase();
            if lower != text {
                folded
                    .entry(lower)
                    .and_modify(|current| {
                        if text < current.as_str() {
                            text.clone_into(current);
                        }
                    })
                    .or_insert_with(|| text.to_owned());
            }
        }
        exact.insert(name);
    }
    Ok(Some(DirNames { exact, folded }))
}
