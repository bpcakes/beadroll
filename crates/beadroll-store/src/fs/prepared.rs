//! A whole file prepared before its atomic installation. Keeping preparation apart lets a merge
//! flush several independent new files concurrently, then install them in journal order.

use std::fs::{File, OpenOptions};
use std::io::{self, Write as _};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};

use beadroll_git::IoError;

use super::{
    Durability, FileMode, Naming, Unflushed, flush_parent, fsync, private_dirs, temporary,
};
use crate::Error;
use crate::failpoint::{Failpoints, Fired};

/// A complete temporary file awaiting atomic installation. Dropping it removes the temporary
/// file without replacing the target. Preparation and installation must share the writer's
/// exclusion of other writes to the same path, as [`super::write_atomic`] requires.
#[must_use = "install the prepared file, or drop it to discard it"]
pub struct PreparedAtomic {
    target: PathBuf,
    temporary: PathBuf,
    file: Option<File>,
    /// How much of it is flushed: whether its directory is, once it is installed.
    durability: Durability,
}

/// Writes and fsyncs a private file beside `path`, without replacing `path` yet; its directory is
/// flushed once it is installed. The returned value can be moved between threads, and can be
/// installed only once. Every preparation for one target must finish or be dropped before another
/// begins for that target.
pub fn prepare_atomic(
    path: &Path,
    data: &[u8],
    failpoints: &Failpoints,
) -> Result<PreparedAtomic, Error> {
    parts(
        path,
        &[data],
        FileMode::Private,
        Durability::Durable,
        failpoints,
    )
}

pub(super) fn parts(
    path: &Path,
    parts: &[&[u8]],
    mode: FileMode,
    durability: Durability,
    failpoints: &Failpoints,
) -> Result<PreparedAtomic, Error> {
    let parent = path.parent().unwrap_or(Path::new("."));
    match mode {
        FileMode::Private => private_dirs(parent, failpoints)?,
        // as `mkdir -p` makes them, under the caller's umask, and flushed as the store's are
        FileMode::Checkout => super::directory::made_dirs(parent, 0o777, failpoints)?,
    }
    let temporary = temporary(path);
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(mode.bits())
        .open(&temporary)
        .map_err(|e| IoError::at(&e, &temporary))?;
    let prepared = PreparedAtomic {
        target: path.to_owned(),
        temporary,
        file: Some(file),
        durability,
    };
    let mut file = prepared
        .file
        .as_ref()
        .ok_or_else(|| Error::io_message("missing prepared file"))?;
    for part in parts {
        file.write_all(part).map_err(|e| IoError::at(&e, path))?;
    }
    if matches!(durability, Durability::Whole | Durability::Durable) {
        if let Some(Fired::Errno(errno)) = failpoints.hit_path("atomic-flush", path) {
            return Err(IoError::at(&io::Error::from_raw_os_error(errno), path).into());
        }
        fsync(file, path)?;
        failpoints.hit_path("atomic-flushed", path);
    }
    Ok(prepared)
}

impl PreparedAtomic {
    /// Installs the complete file and flushes its directory, with the same failpoints after the
    /// flush of the file as `write_atomic`.
    pub fn install(self, failpoints: &Failpoints) -> Result<(), Error> {
        self.install_file(Naming::Now, failpoints).map(drop)
    }

    /// [`PreparedAtomic::install`], leaving the flush of its directory to `unflushed`, which
    /// flushes each directory once however many files were installed in it.
    pub fn install_unflushed(
        self,
        unflushed: &mut Unflushed,
        failpoints: &Failpoints,
    ) -> Result<(), Error> {
        self.install_file(Naming::Batch(unflushed), failpoints)
            .map(drop)
    }

    /// Renames the file into place, then, when it is durable, flushes its directory as `naming`
    /// says. A flush that fails leaves the file installed, reported as the IO error naming its
    /// directory.
    pub(super) fn install_file(
        mut self,
        naming: Naming<'_>,
        failpoints: &Failpoints,
    ) -> Result<File, Error> {
        if let Some(Fired::Errno(errno)) = failpoints.hit_path("atomic-write", &self.target) {
            // as the rename it stands in for would fail: naming its target
            return Err(IoError::at(&io::Error::from_raw_os_error(errno), &self.target).into());
        }
        std::fs::rename(&self.temporary, &self.target)
            .map_err(|e| IoError::at(&e, &self.target))?;
        failpoints.hit_path("atomic-written", &self.target);
        let file = self
            .file
            .take()
            .ok_or_else(|| Error::io_message("missing prepared file"))?;
        if self.durability == Durability::Durable {
            match naming {
                Naming::Now => flush_parent(&self.target, failpoints)?,
                Naming::Batch(unflushed) => unflushed.note(&self.target),
            }
        }
        Ok(file)
    }
}

impl Drop for PreparedAtomic {
    fn drop(&mut self) {
        drop(self.file.take());
        let _ = std::fs::remove_file(&self.temporary);
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;
    use std::os::unix::fs::PermissionsExt as _;

    use super::*;
    use crate::CrashHooks;

    #[test]
    fn preparation_keeps_the_old_target_until_installation_and_drop_discards_it() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("file");
        std::fs::write(&target, b"old").unwrap();
        let prepared = prepare_atomic(&target, b"new", &Failpoints::none()).unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"old");
        assert_eq!(std::fs::read(&prepared.temporary).unwrap(), b"new");
        let temporary = prepared.temporary.clone();
        drop(prepared);
        assert!(!temporary.exists());
        assert_eq!(std::fs::read(&target).unwrap(), b"old");
        prepare_atomic(&target, b"new", &Failpoints::none())
            .unwrap()
            .install(&Failpoints::none())
            .unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"new");
        assert_eq!(
            std::fs::metadata(target).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[test]
    fn failed_installation_preserves_the_target_and_removes_the_temporary_file() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("file");
        std::fs::write(&target, b"old").unwrap();
        let prepared = prepare_atomic(&target, b"new", &Failpoints::none()).unwrap();
        let temporary = prepared.temporary.clone();
        let faults = Failpoints::from_env(
            Some(OsStr::new("atomic-write:file=errno(ENOSPC)")),
            CrashHooks::default(),
        )
        .unwrap();
        assert!(prepared.install(&faults).is_err());
        assert_eq!(faults.hits("atomic-write:file"), 1);
        assert_eq!(std::fs::read(target).unwrap(), b"old");
        assert!(!temporary.exists());
    }

    /// AP01: durable preparation reaches the successful-fsync boundary before any rename;
    /// cache preparation uses the same writer without flushing.
    #[test]
    fn durable_preparation_flushes_before_installation_and_caches_do_not() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("file");
        std::fs::write(&target, b"old").unwrap();
        let faults = Failpoints::from_env(
            Some(OsStr::new(
                "atomic-flushed:file@always=sleep(0);atomic-write:file@always=sleep(0)",
            )),
            CrashHooks::default(),
        )
        .unwrap();
        let prepared = prepare_atomic(&target, b"new", &faults).unwrap();
        assert_eq!(faults.hits("atomic-flushed:file"), 1);
        assert_eq!(faults.hits("atomic-write:file"), 0);
        assert_eq!(std::fs::read(&target).unwrap(), b"old");
        prepared.install(&faults).unwrap();
        assert_eq!(faults.hits("atomic-write:file"), 1);
        assert_eq!(std::fs::read(&target).unwrap(), b"new");
        parts(
            &target,
            &[b"cache"],
            FileMode::Private,
            Durability::Cache,
            &faults,
        )
        .unwrap()
        .install(&faults)
        .unwrap();
        assert_eq!(faults.hits("atomic-flushed:file"), 1);
        assert_eq!(std::fs::read(&target).unwrap(), b"cache");
    }

    /// AP02: a flush error is a preparation error, so no install is possible and the partial
    /// preparation is discarded while the old target survives.
    #[test]
    fn failed_preparation_flush_preserves_the_target_and_discards_the_temporary() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("file");
        std::fs::write(&target, b"old").unwrap();
        let faults = Failpoints::from_env(
            Some(OsStr::new(
                "atomic-flush:file=errno(ENOSPC);atomic-flushed:file=sleep(0)",
            )),
            CrashHooks::default(),
        )
        .unwrap();
        let Err(error) = prepare_atomic(&target, b"new", &faults) else {
            panic!("the flush must fail");
        };
        assert_eq!(error.code(), beadroll_core::code::Code::Io);
        assert_eq!(faults.hits("atomic-flush:file"), 1);
        assert_eq!(faults.hits("atomic-flushed:file"), 0);
        assert_eq!(std::fs::read(&target).unwrap(), b"old");
        assert!(!temporary(&target).exists());
    }
}
