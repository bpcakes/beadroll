use std::fs::{File, OpenOptions};
use std::io;
use std::ops::Deref;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::Path;

use beadroll_git::IoError;

use super::FileMode;

#[derive(Debug)]
#[must_use = "dropping the guard unlocks the file"]
pub(crate) struct LockedFile(File);

impl LockedFile {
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
        // Explicitly unlock before close: a concurrently forked child inherits the fd until exec.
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
