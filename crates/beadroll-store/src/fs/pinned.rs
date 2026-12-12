use std::fs::File;
use std::io::{self, Write as _};
use std::os::fd::{AsFd, OwnedFd};
use std::path::{Path, PathBuf};

use beadroll_git::IoError;
use rustix::fs::{Access, AtFlags, FileType, Mode, OFlags};

use super::names::{not_directory_error, reject_symlink_dir, symlink_directory_error};
use super::{Naming, fsync, private_dirs};
use crate::error::Error;
use crate::failpoint::{Failpoints, Fired};
use crate::journal::paths::{non_regular_attempt_error, symlink_attempt_error};

pub(crate) fn check_dir_writable(path: &Path) -> Result<(), Error> {
    reject_symlink_dir(path)?;
    match rustix::fs::accessat(rustix::fs::CWD, path, Access::WRITE_OK, AtFlags::EACCESS) {
        Ok(()) | Err(rustix::io::Errno::NOENT) => Ok(()),
        Err(error) => Err(IoError::at(&io::Error::from(error), path).into()),
    }
}

pub(crate) fn open_private_dir_nofollow(
    root: &Path,
    hops: &[&str],
    failpoints: &Failpoints,
) -> Result<(OwnedFd, PathBuf), Error> {
    private_dirs(root, failpoints)?;
    let mut dir_fd = rustix::fs::open(
        root,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|error| IoError::at(&io::Error::from(error), root))?;
    let mut current = root.to_path_buf();
    for &hop in hops {
        let next_path = current.join(hop);
        dir_fd = open_or_create_hop(&dir_fd, &current, hop, &next_path, failpoints)?;
        current = next_path;
    }
    Ok((dir_fd, current))
}

fn open_or_create_hop(
    parent: &OwnedFd,
    parent_path: &Path,
    name: &str,
    path: &Path,
    failpoints: &Failpoints,
) -> Result<OwnedFd, Error> {
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    match rustix::fs::openat(parent, name, flags, Mode::empty()) {
        Ok(fd) => return Ok(fd),
        Err(rustix::io::Errno::NOENT) => {}
        Err(error) => return Err(map_dir_open_error(parent, name, error, path)),
    }
    let made = match rustix::fs::mkdirat(parent, name, Mode::RWXU) {
        Ok(()) => true,
        Err(rustix::io::Errno::EXIST) => false,
        Err(error) => return Err(IoError::at(&io::Error::from(error), path).into()),
    };
    if let Err(error) = flush_dir_fd(parent, parent_path, path, failpoints) {
        if made {
            let _ = rustix::fs::unlinkat(parent, name, AtFlags::REMOVEDIR);
        }
        return Err(error);
    }
    rustix::fs::openat(parent, name, flags, Mode::empty())
        .map_err(|error| map_dir_open_error(parent, name, error, path))
}

fn map_dir_open_error(
    parent: &OwnedFd,
    name: &str,
    error: rustix::io::Errno,
    path: &Path,
) -> Error {
    match error {
        rustix::io::Errno::LOOP => symlink_directory_error(path),
        rustix::io::Errno::NOTDIR => {
            if matches!(
                rustix::fs::statat(parent, name, AtFlags::SYMLINK_NOFOLLOW)
                    .map(|stat| FileType::from_raw_mode(stat.st_mode)),
                Ok(FileType::Symlink)
            ) {
                symlink_directory_error(path)
            } else {
                not_directory_error(path)
            }
        }
        other => IoError::at(&io::Error::from(other), path).into(),
    }
}

fn flush_dir_fd(
    dir: impl AsFd,
    dir_path: &Path,
    entry: &Path,
    failpoints: &Failpoints,
) -> Result<(), Error> {
    if let Some(Fired::Errno(errno)) = failpoints.hit_path("dir-flush", entry) {
        return Err(IoError::at(&io::Error::from_raw_os_error(errno), dir_path).into());
    }
    match rustix::fs::fsync(dir) {
        Ok(()) | Err(rustix::io::Errno::INVAL) => Ok(()),
        Err(error) => Err(IoError::at(&io::Error::from(error), dir_path).into()),
    }
}

struct TempGuard<'a> {
    dir: &'a OwnedFd,
    name: &'a str,
    active: bool,
}

impl Drop for TempGuard<'_> {
    fn drop(&mut self) {
        if self.active {
            let _ = rustix::fs::unlinkat(self.dir, self.name, AtFlags::empty());
        }
    }
}

pub(crate) fn write_attempt_in_dir(
    parent_fd: &OwnedFd,
    parent_path: &Path,
    file: &str,
    data: &[u8],
    naming: Naming<'_>,
    failpoints: &Failpoints,
) -> Result<(), Error> {
    let target = parent_path.join(file);
    match rustix::fs::statat(parent_fd, file, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) => match FileType::from_raw_mode(stat.st_mode) {
            FileType::RegularFile => {}
            FileType::Symlink => return Err(symlink_attempt_error(&target)),
            _ => return Err(non_regular_attempt_error(&target)),
        },
        Err(rustix::io::Errno::NOENT) => {}
        Err(error) => return Err(IoError::at(&io::Error::from(error), &target).into()),
    }
    let tmp_name = format!(".{file}.{}.tmp", std::process::id());
    let tmp_path = parent_path.join(&tmp_name);
    let fd = rustix::fs::openat(
        parent_fd,
        &tmp_name,
        OFlags::WRONLY | OFlags::CREATE | OFlags::TRUNC | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
    )
    .map_err(|error| IoError::at(&io::Error::from(error), &tmp_path))?;
    let mut guard = TempGuard {
        dir: parent_fd,
        name: &tmp_name,
        active: true,
    };
    let mut temp_file = File::from(fd);
    temp_file
        .write_all(data)
        .map_err(|error| IoError::at(&error, &target))?;
    if let Some(Fired::Errno(errno)) = failpoints.hit_path("atomic-flush", &target) {
        return Err(IoError::at(&io::Error::from_raw_os_error(errno), &target).into());
    }
    fsync(&temp_file, &target)?;
    failpoints.hit_path("atomic-flushed", &target);
    if let Some(Fired::Errno(errno)) = failpoints.hit_path("atomic-write", &target) {
        return Err(IoError::at(&io::Error::from_raw_os_error(errno), &target).into());
    }
    rustix::fs::renameat(parent_fd, &tmp_name, parent_fd, file)
        .map_err(|error| IoError::at(&io::Error::from(error), &target))?;
    guard.active = false;
    failpoints.hit_path("atomic-written", &target);
    drop(temp_file);
    match naming {
        Naming::Now => flush_dir_fd(parent_fd, parent_path, &target, failpoints)?,
        Naming::Batch(unflushed) => unflushed.note(&target),
    }
    Ok(())
}
