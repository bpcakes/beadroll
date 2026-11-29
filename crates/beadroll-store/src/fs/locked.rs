//! An exclusive file lock (`flock`) unlocked before its descriptor closes.

use std::fs::{File, OpenOptions};
use std::io;
use std::ops::Deref;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::Path;

use beadroll_git::IoError;

use super::FileMode;

/// An open file holding an exclusive `flock(2)` lock, unlocked when dropped rather than left for
/// the last descriptor's close: a child another thread starts between `open` and `exec` inherits a
/// copy of every open descriptor until `exec` closes it, which would otherwise keep the lock held
/// past the guard's lifetime (roll-x9x5).
#[derive(Debug)]
#[must_use = "dropping the guard unlocks the file"]
pub(crate) struct LockedFile(File);

impl LockedFile {
    /// Opens or creates a private lock file at `path` and locks it exclusively.
    pub(crate) fn open(path: &Path) -> Result<Self, IoError> {
        let file = OpenOptions::new()
            .read(true)
            .append(true)
            .create(true)
            .mode(FileMode::Private.bits())
            .open(path)
            .map_err(|error| IoError::at(&error, path))?;
        file.lock().map_err(|error| IoError::at(&error, path))?;
        Ok(Self(file))
    }

    /// Locks `file` exclusively.
    pub(crate) fn lock(file: File) -> io::Result<Self> {
        file.lock()?;
        Ok(Self(file))
    }
}

impl Deref for LockedFile {
    type Target = File;

    fn deref(&self) -> &File {
        &self.0
    }
}

impl Drop for LockedFile {
    fn drop(&mut self) {
        // Should the explicit unlock fail, dropping the inner `File` still closes our descriptor.
        let _ = self.0.unlock();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dropping_a_locked_file_unlocks_it_while_cloned_descriptors_remain_open() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lock");
        let guard = LockedFile::open(&path).unwrap();
        let inherited = guard.try_clone().unwrap();
        let probe = File::options().read(true).write(true).open(&path).unwrap();
        assert!(matches!(
            probe.try_lock_shared(),
            Err(std::fs::TryLockError::WouldBlock)
        ));
        drop(guard);
        probe
            .try_lock()
            .expect("LockedFile::open unlocked before inherited descriptor closed");
        drop(probe);
        drop(inherited);

        let data = dir.path().join("texts");
        std::fs::write(&data, b"header").unwrap();
        let opened = File::options().read(true).write(true).open(&data).unwrap();
        let guard = LockedFile::lock(opened).unwrap();
        let inherited = guard.try_clone().unwrap();
        let probe = File::options().read(true).write(true).open(&data).unwrap();
        assert!(matches!(
            probe.try_lock_shared(),
            Err(std::fs::TryLockError::WouldBlock)
        ));
        drop(guard);
        probe
            .try_lock()
            .expect("LockedFile::lock unlocked before inherited descriptor closed");
        drop(inherited);
    }
}
