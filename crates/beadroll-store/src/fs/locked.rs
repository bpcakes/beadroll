use std::ffi::OsStr;
use std::fs::{File, OpenOptions, TryLockError};
use std::io;
use std::ops::Deref;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::path::Path;
use std::time::Duration;

use beadroll_git::{Cancel, Deadline, IoError};
use rustix::fs::{AtFlags, FileType, Mode, OFlags};

use super::FileMode;
use crate::error::Error;

const INITIAL_LOCK_BACKOFF: Duration = Duration::from_millis(2);
const MAX_LOCK_BACKOFF: Duration = Duration::from_millis(25);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LockCreate {
    Create,
    ExistingOnly,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LockIdentity {
    Valid,
    UnlinkedOrReplaced,
}

#[derive(Debug)]
#[must_use = "handle Acquired, Busy, and Missing owner-lock states explicitly"]
pub enum OwnerLock {
    Acquired(LockedFile),
    Busy,
    Missing,
}

#[derive(Clone, Copy)]
enum LockTarget<'a> {
    Path(LockCreate),
    Sibling {
        dir: &'a OwnedFd,
        name: &'a OsStr,
        check_location: &'a dyn Fn() -> Result<(), Error>,
    },
}

impl LockTarget<'_> {
    fn open(self, path: &Path) -> Result<File, Error> {
        let (dir, name, create) = match self {
            Self::Path(create) => (rustix::fs::CWD, path.as_os_str(), create),
            Self::Sibling {
                dir,
                name,
                check_location,
            } => {
                check_location()?;
                (dir.as_fd(), name, LockCreate::Create)
            }
        };
        let file = open_lock_file(create, |flags| {
            rustix::fs::openat(dir, name, flags, Mode::RUSR | Mode::WUSR)
        })
        .map(File::from)
        .map_err(|error| IoError::at(&io::Error::from(error), path))?;
        let label = match self {
            Self::Path(_) => None,
            Self::Sibling { .. } => Some("--cursor-file lock"),
        };
        let meta = ensure_regular_file(&file, path, label)?;
        match self {
            Self::Path(LockCreate::Create) => enforce_private_mode(&file, &meta, path)?,
            Self::Path(LockCreate::ExistingOnly) => {}
            Self::Sibling { .. } => {
                // A writable lock outside the store may be owned by another user.
                let _ = enforce_private_mode(&file, &meta, path);
            }
        }
        Ok(file)
    }
}

fn open_lock_file(
    create: LockCreate,
    mut open: impl FnMut(OFlags) -> rustix::io::Result<OwnedFd>,
) -> rustix::io::Result<OwnedFd> {
    let flags =
        OFlags::RDWR | OFlags::APPEND | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
    if create == LockCreate::Create {
        match open(flags | OFlags::CREATE) {
            // On macOS a concurrent creator can win even when open(O_CREAT) returns ENOENT.
            Err(rustix::io::Errno::NOENT) => {}
            result => return result,
        }
    }
    open(flags)
}

fn check_limits(deadline: Deadline, cancel: Option<&Cancel>) -> Result<(), Error> {
    if let Some(cancel) = cancel {
        cancel.check()?;
    }
    if deadline.expired() {
        return Err(Error::Timeout);
    }
    Ok(())
}

fn ensure_regular_file(
    file: &File,
    path: &Path,
    label: Option<&str>,
) -> Result<std::fs::Metadata, Error> {
    let meta = file.metadata().map_err(|error| IoError::at(&error, path))?;
    if !meta.file_type().is_file() {
        if let Some(label) = label {
            return Err(Error::Validation(format!(
                "{label} must be a regular file: {}",
                path.display()
            )));
        }
        return Err(IoError::at(
            &io::Error::new(
                io::ErrorKind::InvalidInput,
                "lock path is not a regular file",
            ),
            path,
        )
        .into());
    }
    Ok(meta)
}

fn enforce_private_mode(file: &File, meta: &std::fs::Metadata, path: &Path) -> Result<(), Error> {
    if (meta.mode() & 0o777) != 0o600 {
        rustix::fs::fchmod(file, Mode::RUSR | Mode::WUSR)
            .map_err(|error| IoError::at(&io::Error::from(error), path))?;
    }
    Ok(())
}

#[derive(Debug)]
#[must_use = "dropping the guard unlocks the file"]
pub struct LockedFile(File);

impl LockedFile {
    pub(crate) fn open(path: &Path) -> Result<Self, IoError> {
        Self::open_waiting(path, || ())
    }

    pub(crate) fn open_waiting(path: &Path, waiting: impl FnOnce()) -> Result<Self, IoError> {
        let file = OpenOptions::new()
            .read(true)
            .append(true)
            .create(true)
            .mode(FileMode::Private.bits())
            .open(path)
            .map_err(|error| IoError::at(&error, path))?;
        match file.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => {
                waiting();
                file.lock().map_err(|error| IoError::at(&error, path))?;
            }
            Err(TryLockError::Error(error)) => return Err(IoError::at(&error, path)),
        }
        Ok(Self(file))
    }

    pub(crate) fn lock(file: File) -> io::Result<Self> {
        file.lock()?;
        Ok(Self(file))
    }

    pub fn open_until(
        path: &Path,
        create: LockCreate,
        deadline: Deadline,
        cancel: Option<&Cancel>,
    ) -> Result<Self, Error> {
        Self::open_until_with(path, LockTarget::Path(create), deadline, cancel, || {})
    }

    pub(crate) fn open_sibling_until(
        dir: &OwnedFd,
        name: &OsStr,
        path: &Path,
        deadline: Deadline,
        cancel: Option<&Cancel>,
        check_location: impl Fn() -> Result<(), Error>,
    ) -> Result<Self, Error> {
        Self::open_until_with(
            path,
            LockTarget::Sibling {
                dir,
                name,
                check_location: &check_location,
            },
            deadline,
            cancel,
            || {},
        )
    }

    fn open_until_with(
        path: &Path,
        target: LockTarget<'_>,
        deadline: Deadline,
        cancel: Option<&Cancel>,
        mut on_would_block: impl FnMut(),
    ) -> Result<Self, Error> {
        let max_backoff = match target {
            LockTarget::Path(_) => MAX_LOCK_BACKOFF,
            LockTarget::Sibling { .. } => Duration::from_millis(50),
        };
        let mut backoff = INITIAL_LOCK_BACKOFF;
        let mut held = None;
        loop {
            check_limits(deadline, cancel)?;
            let file = match held.take() {
                Some(file) => file,
                None => target.open(path)?,
            };
            check_limits(deadline, cancel)?;
            match file.try_lock() {
                Ok(()) => {
                    let guard = Self(file);
                    check_limits(deadline, cancel)?;
                    if let LockTarget::Sibling { dir, name, .. } = target {
                        if guard.verify_at(dir, name, path)? == LockIdentity::Valid {
                            return Ok(guard);
                        }
                    } else {
                        return Ok(guard);
                    }
                }
                Err(TryLockError::WouldBlock) => {
                    on_would_block();
                    if matches!(target, LockTarget::Path(_)) {
                        held = Some(file);
                    }
                }
                Err(TryLockError::Error(err))
                    if err.kind() == io::ErrorKind::Interrupted
                        && matches!(target, LockTarget::Sibling { .. }) => {}
                Err(TryLockError::Error(error)) => return Err(IoError::at(&error, path).into()),
            }
            check_limits(deadline, cancel)?;
            let wake = Deadline::after(backoff).min(deadline);
            if let Some(cancel) = cancel {
                cancel.sleep_until(wake)?;
            } else if let Some(remaining) = wake.remaining() {
                std::thread::sleep(remaining);
            }
            backoff = (backoff * 2).min(max_backoff);
        }
    }

    pub fn create_new_locked(path: &Path) -> Result<Self, Error> {
        let flags = OFlags::RDWR
            | OFlags::CREATE
            | OFlags::EXCL
            | OFlags::CLOEXEC
            | OFlags::NOFOLLOW
            | OFlags::NONBLOCK;
        let file = rustix::fs::open(path, flags, Mode::RUSR | Mode::WUSR)
            .map(File::from)
            .map_err(|error| IoError::at(&io::Error::from(error), path))?;
        let meta = ensure_regular_file(&file, path, None)?;
        enforce_private_mode(&file, &meta, path)?;
        match file.try_lock() {
            Ok(()) => Ok(Self(file)),
            Err(TryLockError::WouldBlock) => {
                Err(IoError::at(&io::Error::from(io::ErrorKind::WouldBlock), path).into())
            }
            Err(TryLockError::Error(error)) => Err(IoError::at(&error, path).into()),
        }
    }

    pub fn try_open_existing(path: &Path) -> Result<OwnerLock, Error> {
        let flags = OFlags::RDWR | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
        let file = match rustix::fs::open(path, flags, Mode::empty()) {
            Ok(fd) => File::from(fd),
            Err(rustix::io::Errno::NOENT) => return Ok(OwnerLock::Missing),
            Err(error) => return Err(IoError::at(&io::Error::from(error), path).into()),
        };
        ensure_regular_file(&file, path, None)?;
        match file.try_lock() {
            Ok(()) => Ok(OwnerLock::Acquired(Self(file))),
            Err(TryLockError::WouldBlock) => Ok(OwnerLock::Busy),
            Err(TryLockError::Error(error)) => Err(IoError::at(&error, path).into()),
        }
    }

    pub fn verify_path(&self, path: &Path) -> Result<LockIdentity, Error> {
        self.verify_at(rustix::fs::CWD, path.as_os_str(), path)
    }

    pub(crate) fn verify_at(
        &self,
        dir: impl AsFd,
        name: &OsStr,
        path: &Path,
    ) -> Result<LockIdentity, Error> {
        let fd_meta = rustix::fs::fstat(&self.0)
            .map_err(|error| IoError::at(&io::Error::from(error), path))?;
        let path_meta = match rustix::fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(meta) => meta,
            Err(rustix::io::Errno::NOENT) => return Ok(LockIdentity::UnlinkedOrReplaced),
            Err(error) => return Err(IoError::at(&io::Error::from(error), path).into()),
        };
        let same = FileType::from_raw_mode(path_meta.st_mode) == FileType::RegularFile
            && fd_meta.st_dev == path_meta.st_dev
            && fd_meta.st_ino == path_meta.st_ino
            && fd_meta.st_nlink > 0;
        Ok(if same {
            LockIdentity::Valid
        } else {
            LockIdentity::UnlinkedOrReplaced
        })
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
    fn concurrent_lock_creation_retries_a_missing_entry_without_recreating_it() {
        let winner = tempfile::tempfile().unwrap();
        let mut calls = Vec::new();
        let file = open_lock_file(LockCreate::Create, |flags| {
            calls.push(flags);
            if flags.contains(OFlags::CREATE) {
                return Err(rustix::io::Errno::NOENT);
            }
            Ok(winner.try_clone().unwrap().into())
        })
        .unwrap();
        assert_eq!(calls.len(), 2);
        assert!(calls[0].contains(OFlags::NOFOLLOW | OFlags::CLOEXEC));
        assert_eq!(calls[0] - OFlags::CREATE, calls[1]);
        assert_eq!(
            File::from(file).metadata().unwrap().ino(),
            winner.metadata().unwrap().ino()
        );

        for (create, error) in [
            (LockCreate::ExistingOnly, rustix::io::Errno::NOENT),
            (LockCreate::Create, rustix::io::Errno::ACCESS),
        ] {
            let mut attempts = 0;
            assert_eq!(
                open_lock_file(create, |_| {
                    attempts += 1;
                    Err(error)
                })
                .unwrap_err(),
                error
            );
            assert_eq!(attempts, 1);
        }
    }

    #[test]
    fn sibling_lock_rechecks_the_parent_before_recreating_a_contended_entry() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = File::open(tmp.path()).unwrap().into();
        let path = tmp.path().join("lock");
        let _held = LockedFile::open(&path).unwrap();
        let moved = std::cell::Cell::new(false);
        let invalid = Error::Validation("parent moved".to_owned());
        let target = LockTarget::Sibling {
            dir: &dir,
            name: OsStr::new("lock"),
            check_location: &|| {
                if moved.get() {
                    Err(invalid.clone())
                } else {
                    Ok(())
                }
            },
        };
        let err = LockedFile::open_until_with(
            &path,
            target,
            Deadline::after(Duration::from_secs(5)),
            None,
            || {
                moved.set(true);
                std::fs::remove_file(&path).unwrap();
            },
        )
        .unwrap_err();
        assert_eq!(err, invalid);
        assert!(!path.exists());
    }

    #[test]
    fn waiting_is_called_only_when_another_descriptor_holds_the_lock() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lock");
        let mut called = 0;
        let free = LockedFile::open_waiting(&path, || called += 1).unwrap();
        assert_eq!(called, 0, "a free lock is taken without waiting");
        drop(free);
        let held = LockedFile::open(&path).unwrap();
        let (told, heard) = std::sync::mpsc::channel();
        let waiter = std::thread::spawn(move || {
            LockedFile::open_waiting(&path, || told.send(()).unwrap()).map(drop)
        });
        heard
            .recv_timeout(std::time::Duration::from_secs(30))
            .expect("the waiter found the lock held");
        drop(held);
        waiter
            .join()
            .unwrap()
            .expect("the waiter takes the lock once it is let go");
    }

    fn assert_unlocks_before_close(path: &Path, guard: LockedFile) {
        let inherited = guard.try_clone().unwrap();
        let probe = File::options().read(true).write(true).open(path).unwrap();
        assert!(matches!(
            probe.try_lock_shared(),
            Err(std::fs::TryLockError::WouldBlock)
        ));
        drop(guard);
        probe
            .try_lock()
            .expect("unlocked while inherited descriptor is open");
        drop(probe);
        drop(inherited);
    }

    #[test]
    fn dropping_a_locked_file_unlocks_it_while_cloned_descriptors_remain_open() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lock");
        assert_unlocks_before_close(&path, LockedFile::open(&path).unwrap());

        let data = dir.path().join("texts");
        std::fs::write(&data, b"header").unwrap();
        let opened = File::options().read(true).write(true).open(&data).unwrap();
        assert_unlocks_before_close(&data, LockedFile::lock(opened).unwrap());
    }

    #[test]
    fn open_until_honors_cancellation_deadlines_non_creating_mode_and_path_verification() {
        use std::sync::Arc;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("board.lock");
        let missing = LockedFile::open_until(
            &path,
            LockCreate::ExistingOnly,
            Deadline::after(Duration::from_secs(5)),
            None,
        );
        assert!(matches!(missing, Err(Error::Io(_))));
        assert!(!path.exists(), "ExistingOnly must not create the lock file");

        let held = LockedFile::open_until(
            &path,
            LockCreate::Create,
            Deadline::after(Duration::from_secs(5)),
            None,
        )
        .unwrap();
        assert_eq!(held.verify_path(&path).unwrap(), LockIdentity::Valid);

        // Deadline expiry returns Error::Timeout while held.
        let timed = LockedFile::open_until(
            &path,
            LockCreate::ExistingOnly,
            Deadline::after(Duration::from_millis(30)),
            None,
        );
        assert_eq!(timed.unwrap_err(), Error::Timeout);

        // Cancellation wakes open_until immediately after observing WouldBlock.
        let cancel = Arc::new(Cancel::new().unwrap());
        let cancel_bg = Arc::clone(&cancel);
        let path_bg = path.clone();
        let (blocked_tx, blocked_rx) = std::sync::mpsc::channel();
        let waiter = std::thread::spawn(move || {
            let mut notified = false;
            LockedFile::open_until_with(
                &path_bg,
                LockTarget::Path(LockCreate::ExistingOnly),
                Deadline::after(Duration::from_secs(30)),
                Some(&cancel_bg),
                || {
                    if !notified {
                        notified = true;
                        blocked_tx.send(()).unwrap();
                    }
                },
            )
        });
        blocked_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("waiter observed WouldBlock");
        cancel.cancel();
        assert_eq!(waiter.join().unwrap().unwrap_err(), Error::Cancelled);

        // Unlinking or replacing the lock file is detected by verify_path.
        std::fs::remove_file(&path).unwrap();
        assert_eq!(
            held.verify_path(&path).unwrap(),
            LockIdentity::UnlinkedOrReplaced
        );
        std::fs::write(&path, b"").unwrap();
        assert_eq!(
            held.verify_path(&path).unwrap(),
            LockIdentity::UnlinkedOrReplaced
        );
        drop(held);
    }

    #[test]
    fn board_locks_reject_symlinks_and_fifos_without_blocking() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real.lock");
        std::fs::write(&real, b"").unwrap();
        let symlink = dir.path().join("link.lock");
        std::os::unix::fs::symlink(&real, &symlink).unwrap();
        assert!(matches!(
            LockedFile::open_until(
                &symlink,
                LockCreate::ExistingOnly,
                Deadline::after(Duration::from_secs(5)),
                None,
            ),
            Err(Error::Io(_))
        ));
        assert!(matches!(
            LockedFile::create_new_locked(&symlink),
            Err(Error::Io(_))
        ));
        assert!(matches!(
            LockedFile::try_open_existing(&symlink),
            Err(Error::Io(_))
        ));

        let fifo = dir.path().join("fifo.lock");
        assert!(
            std::process::Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .unwrap()
                .success()
        );
        assert!(matches!(
            LockedFile::open_until(
                &fifo,
                LockCreate::ExistingOnly,
                Deadline::after(Duration::from_secs(5)),
                None,
            ),
            Err(Error::Io(_))
        ));
        assert!(matches!(
            LockedFile::try_open_existing(&fifo),
            Err(Error::Io(_))
        ));
    }

    #[test]
    fn staging_owner_lock_distinguishes_missing_busy_and_acquired() {
        let dir = tempfile::tempdir().unwrap();
        let owner = dir.path().join(".owner.lock");
        assert!(matches!(
            LockedFile::try_open_existing(&owner).unwrap(),
            OwnerLock::Missing
        ));

        let live = LockedFile::create_new_locked(&owner).unwrap();
        assert_eq!(std::fs::metadata(&owner).unwrap().mode() & 0o777, 0o600);
        assert!(LockedFile::create_new_locked(&owner).is_err());
        assert!(matches!(
            LockedFile::try_open_existing(&owner).unwrap(),
            OwnerLock::Busy
        ));
        drop(live);

        assert!(matches!(
            LockedFile::try_open_existing(&owner).unwrap(),
            OwnerLock::Acquired(_)
        ));
    }
}
