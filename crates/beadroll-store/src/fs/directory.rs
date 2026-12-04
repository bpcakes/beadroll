//! Directory flushes: `fsync(2)` of a file makes its bytes durable, never the entry that names it.
//! A file renamed or linked into place, a segment created and a directory made are each undone by
//! a power loss until the directory that holds them is flushed too, after which the entry stays as
//! far as `fsync(2)` reaches: on macOS it hands the data to the drive, whose cache a power loss may
//! still empty (bead never pays for `F_FULLFSYNC`; the remote is the durable copy). Every Format 1
//! install flushes its directory before the command that made it answers; the disposable caches
//! and the journal memo never do, since a power loss costing them costs a replay.
//!
//! A flush that fails, or a process that dies before it, leaves an entry in place that a power
//! loss may still undo, and a later process finding it there cannot tell. So a directory whose
//! flush fails is removed again, for the next writer to make and flush anew; a journal's segment
//! is flushed before its first record, so that the next append, finding it empty, flushes again;
//! and a machine's first segment and its first accepted claim in a workspace flush every directory
//! up to `BEAD_HOME`'s own entry, `BEAD_HOME` holding the machine's identity, so that neither lands
//! in a directory, or under an identity, a power loss could take back. What remains is a directory
//! whose maker died between making and flushing it: until a first segment or first claim flushes
//! the directories above it, a power loss may take it back with what was installed in it since,
//! mostly what the remote holds (an ownership attempt is published as soon as it is flushed, and a
//! merge's copies are fetched again by the next sync).

use std::collections::BTreeMap;
use std::fs::DirBuilder;
use std::io;
use std::os::unix::fs::DirBuilderExt as _;
use std::path::{Path, PathBuf};

use beadroll_git::IoError;
use rustix::fs::{Mode, OFlags};

use crate::error::Error;
use crate::failpoint::{Failpoints, Fired};

/// The directory that holds `entry`: `.` for a bare name.
pub(super) fn parent_of(entry: &Path) -> &Path {
    match entry.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    }
}

/// Flushes the directory that holds `entry` (a file installed, a segment created or a directory
/// made), so that a power loss after it leaves `entry` there. The failpoint `dir-flush:<part>`
/// fires first for an entry whose path holds `<part>`, and fails the flush there with
/// `errno(NAME)`. A failure is the IO error naming the directory: `entry` is in place by then and
/// readers may see it, but a power loss may still take it back.
pub fn flush_parent(entry: &Path, failpoints: &Failpoints) -> Result<(), Error> {
    flush_dir(parent_of(entry), entry, failpoints)
}

/// Flushes the directory that holds `entry`, then each directory above it up to the one that holds
/// `top`, so that `top`'s own entry is flushed too; each as [`flush_parent`] flushes one, named by
/// the entry it holds (the failpoint `dir-flush:<part>`). A machine's first segment or first
/// accepted claim in a workspace makes the directories leading to it, `BEAD_HOME`, which holds the
/// identity, and `BEAD_HOME`'s own entry durable this way, whoever made them. An `entry` outside
/// `top` flushes its own directory alone.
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

/// `path` and any missing parents made with `mode` (less the umask, as `mkdir` gives it), each
/// flushed into the directory above it so that a power loss does not take it back with the files
/// later installed in it ([`flush_parent`], the failpoint `dir-flush:<part>` naming the directory
/// made). A race loser is fine and flushes the winner's directory too; a file in the way is an
/// error. A directory this call made whose flush fails is removed again, so that the next call
/// makes and flushes it anew rather than finding it there unflushed.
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
                // only an empty directory goes: one another writer has put a file in stays
                let _ = std::fs::remove_dir(folder);
            }
            return Err(error);
        }
    }
    Ok(())
}

/// Flushes `dir`, which `entry` was made in: the entry names the failpoint.
fn flush_dir(dir: &Path, entry: &Path, failpoints: &Failpoints) -> Result<(), Error> {
    if let Some(Fired::Errno(errno)) = failpoints.hit_path("dir-flush", entry) {
        // as the flush it stands in for would fail: naming the directory
        return Err(IoError::at(&io::Error::from_raw_os_error(errno), dir).into());
    }
    let named = |error: rustix::io::Errno| Error::Io(IoError::at(&io::Error::from(error), dir));
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
    let folder = match rustix::fs::open(dir, flags, Mode::empty()) {
        Ok(folder) => folder,
        // EACCES: a directory its user may write in but not read, such as an export's drop box,
        // cannot be opened to be flushed, and the file is in it already. Store directories are
        // the user's own and 0700, so this is never one of them (PostgreSQL's `fsync_fname`
        // passes over it too).
        Err(rustix::io::Errno::ACCESS) => return Ok(()),
        Err(error) => return Err(named(error)),
    };
    match rustix::fs::fsync(&folder) {
        // EINVAL: a file system that cannot flush a directory keeps its entries as it keeps them,
        // and failing every write there would leave bead unusable on it (PostgreSQL's
        // `fsync_fname` makes the same exception)
        Ok(()) | Err(rustix::io::Errno::INVAL) => Ok(()),
        Err(error) => Err(named(error)),
    }
}

/// Directories that gained or replaced an entry not yet flushed into them, each flushed once
/// however many entries it gained: a merge installs each file it brings in into one of a few
/// directories, and flushes them at its end rather than once a file, which on a first sync of a
/// thousand attempt files is a thousand flushes of one directory. Dropped without
/// [`Unflushed::flush`] (the merge failed), the entries are left as a crash before the flush
/// would leave them: in place, but undone by a power loss, and fetched again by the next sync.
#[derive(Debug, Default)]
pub struct Unflushed {
    /// Each directory, with the first entry it gained since, which names its flush's failpoint.
    dirs: BTreeMap<PathBuf, PathBuf>,
}

impl Unflushed {
    /// None yet.
    pub fn new() -> Unflushed {
        Unflushed::default()
    }

    /// Keeps that the directory holding `entry`, just installed, is to be flushed.
    pub(crate) fn note(&mut self, entry: &Path) {
        let dir = parent_of(entry);
        if !self.dirs.contains_key(dir) {
            self.dirs.insert(dir.to_owned(), entry.to_owned());
        }
    }

    /// Flushes each directory kept, in name order, as [`flush_parent`] flushes one: the failpoint
    /// `dir-flush:<part>` fires once a directory, for the first entry it gained. Stops at the
    /// first directory that cannot be flushed, with the IO error naming it.
    pub fn flush(self, failpoints: &Failpoints) -> Result<(), Error> {
        for (dir, entry) in &self.dirs {
            flush_dir(dir, entry, failpoints)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
