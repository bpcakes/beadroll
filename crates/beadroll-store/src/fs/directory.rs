use std::collections::BTreeMap;
use std::fs::DirBuilder;
use std::io;
use std::os::unix::fs::DirBuilderExt as _;
use std::path::{Path, PathBuf};

use beadroll_git::IoError;
use rustix::fs::{Mode, OFlags};

use crate::error::Error;
use crate::failpoint::{Failpoints, Fired};

pub(super) fn parent_of(entry: &Path) -> &Path {
    match entry.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        None if entry.has_root() => entry,
        _ => Path::new("."),
    }
}

pub fn flush_parent(entry: &Path, failpoints: &Failpoints) -> Result<(), Error> {
    flush_dir(parent_of(entry), entry, failpoints)
}

pub(crate) fn flush_up_to(entry: &Path, top: &Path, failpoints: &Failpoints) -> Result<(), Error> {
    let mut at = entry;
    loop {
        flush_parent(at, failpoints)?;
        let dir = parent_of(at);
        if at == top || !at.starts_with(top) || dir == at {
            return Ok(());
        }
        at = dir;
    }
}

pub(super) fn made_dirs(path: &Path, mode: u32, failpoints: &Failpoints) -> Result<(), Error> {
    let mut missing = Vec::new();
    let mut at = path;
    while !at.is_dir() {
        let Some(parent) = at.parent().filter(|p| *p != at) else {
            break;
        };
        missing.push(at);
        at = if parent.as_os_str().is_empty() {
            Path::new(".")
        } else {
            parent
        };
    }
    for folder in missing.into_iter().rev() {
        let made = match DirBuilder::new().mode(mode).create(folder) {
            Ok(()) => true,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists && folder.is_dir() => false,
            Err(error) => return Err(IoError::at(&error, folder).into()),
        };
        if let Err(error) = flush_parent(folder, failpoints) {
            if made {
                let _ = std::fs::remove_dir(folder);
            }
            return Err(error);
        }
    }
    Ok(())
}

fn flush_dir(dir: &Path, entry: &Path, failpoints: &Failpoints) -> Result<(), Error> {
    if let Some(Fired::Errno(errno)) = failpoints.hit_path("dir-flush", entry) {
        return Err(IoError::at(&io::Error::from_raw_os_error(errno), dir).into());
    }
    let named = |error: rustix::io::Errno| Error::Io(IoError::at(&io::Error::from(error), dir));
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
    let folder = match rustix::fs::open(dir, flags, Mode::empty()) {
        Ok(folder) => folder,
        Err(rustix::io::Errno::ACCESS) => return Ok(()),
        Err(error) => return Err(named(error)),
    };
    match rustix::fs::fsync(&folder) {
        Ok(()) | Err(rustix::io::Errno::INVAL) => Ok(()),
        Err(error) => Err(named(error)),
    }
}

#[derive(Debug, Default)]
pub struct Unflushed {
    dirs: BTreeMap<PathBuf, PathBuf>,
}

impl Unflushed {
    pub fn new() -> Unflushed {
        Unflushed::default()
    }

    pub(crate) fn note(&mut self, entry: &Path) {
        let dir = parent_of(entry);
        if !self.dirs.contains_key(dir) {
            self.dirs.insert(dir.to_owned(), entry.to_owned());
        }
    }

    pub fn flush(self, failpoints: &Failpoints) -> Result<(), Error> {
        for (dir, entry) in &self.dirs {
            flush_dir(dir, entry, failpoints)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
