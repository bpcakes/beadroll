use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, Read as _};
use std::os::fd::{AsFd, OwnedFd};
use std::path::{Path, PathBuf};

use beadroll_core::json::{self, Object, Value};
use beadroll_git::IoError;
use rustix::fs::{AtFlags, Dir, FileType, Mode, OFlags};

use crate::FileKey;
use crate::error::Error;
use crate::failpoint::Failpoints;
use crate::fs::{open_for_read_at, open_or_create_subdir_at, open_regular_at};

pub(super) fn open_existing_dir_if_present(dir: &Path) -> Result<Option<OwnedFd>, Error> {
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    match rustix::fs::open(dir, flags, Mode::empty()) {
        Ok(fd) => Ok(Some(fd)),
        Err(rustix::io::Errno::NOENT) => Ok(None),
        Err(err) => Err(map_dir_open_error(dir, err)),
    }
}

pub(super) fn open_existing_dir_nofollow(dir: &Path) -> Result<OwnedFd, Error> {
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    rustix::fs::open(dir, flags, Mode::empty()).map_err(|err| map_dir_open_error(dir, err))
}

fn map_dir_open_error(dir: &Path, err: rustix::io::Errno) -> Error {
    match err {
        rustix::io::Errno::LOOP => Error::io_message(format!(
            "refusing to follow symlink directory: {}",
            dir.display()
        )),
        rustix::io::Errno::NOTDIR => {
            if matches!(
                std::fs::symlink_metadata(dir),
                Ok(meta) if meta.file_type().is_symlink()
            ) {
                Error::io_message(format!(
                    "refusing to follow symlink directory: {}",
                    dir.display()
                ))
            } else {
                IoError::at(&io::Error::from(err), dir).into()
            }
        }
        other => IoError::at(&io::Error::from(other), dir).into(),
    }
}

pub(super) fn read_regular_json(path: &Path, max_bytes: u64) -> Result<Option<Object>, Error> {
    Ok(read_keyed_json_at(rustix::fs::CWD, path.as_os_str(), path, max_bytes)?.map(|(obj, _)| obj))
}

pub(super) fn read_regular_json_at(
    dir_fd: &OwnedFd,
    dir_path: &Path,
    file_name: &str,
    max_bytes: u64,
) -> Result<Option<Object>, Error> {
    Ok(read_keyed_json_at(
        dir_fd,
        OsStr::new(file_name),
        &dir_path.join(file_name),
        max_bytes,
    )?
    .map(|(obj, _)| obj))
}

pub(super) fn read_bounded_regular_at(
    dir_fd: impl AsFd,
    name: &OsStr,
    path: &Path,
    max_bytes: u64,
    non_regular: impl FnOnce() -> Error,
    oversized: impl FnOnce() -> Error,
) -> Result<Option<Vec<u8>>, Error> {
    Ok(
        read_keyed_regular_at(dir_fd, name, path, max_bytes, non_regular, oversized)?
            .map(|(bytes, _)| bytes),
    )
}

fn read_keyed_regular_at(
    dir_fd: impl AsFd,
    name: &OsStr,
    path: &Path,
    max_bytes: u64,
    non_regular: impl FnOnce() -> Error,
    oversized: impl FnOnce() -> Error,
) -> Result<Option<(Vec<u8>, FileKey)>, Error> {
    let Some(file) = crate::fs::if_present(path, open_for_read_at(dir_fd, name))? else {
        return Ok(None);
    };
    let meta = file.metadata().map_err(|err| IoError::at(&err, path))?;
    let key = FileKey::of_meta(&meta).ok_or_else(non_regular)?;
    if meta.len() > max_bytes {
        return Err(oversized());
    }
    let mut bytes = Vec::with_capacity(usize::try_from(meta.len()).unwrap_or(0));
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|err| IoError::at(&err, path))?;
    if bytes.len() as u64 > max_bytes {
        return Err(oversized());
    }
    Ok(Some((bytes, key)))
}

pub(super) fn read_keyed_json_at(
    dir_fd: impl AsFd,
    name: &OsStr,
    path: &Path,
    max_bytes: u64,
) -> Result<Option<(Object, FileKey)>, Error> {
    let Some((bytes, key)) = read_keyed_regular_at(
        dir_fd,
        name,
        path,
        max_bytes,
        || {
            IoError::at(
                &io::Error::new(io::ErrorKind::InvalidInput, "not a regular file"),
                path,
            )
            .into()
        },
        || {
            Error::Config(format!(
                "{} exceeds maximum size of {max_bytes} bytes",
                path.display()
            ))
        },
    )?
    else {
        return Ok(None);
    };
    if std::str::from_utf8(&bytes).is_err() {
        return Err(Error::Config(format!(
            "{} is not valid UTF-8",
            path.display()
        )));
    }
    let parsed = json::parse_strict(&bytes)
        .map_err(|err| Error::Config(format!("{}: {err}", path.display())))?;
    match parsed.value {
        Value::Object(obj) => Ok(Some((*obj, key))),
        _ => Err(Error::Config(format!(
            "{} must hold a JSON object",
            path.display()
        ))),
    }
}

pub(super) fn open_pinned_regular_at(
    dir_fd: &OwnedFd,
    file_name: impl AsRef<OsStr>,
) -> Result<File, io::Error> {
    let (file, _) = open_regular_at(dir_fd, file_name, "file")?;
    Ok(file)
}

pub(super) fn open_verified_subdir_at(
    parent_fd: &OwnedFd,
    parent_path: &Path,
    sub_name: &str,
    expected_dev: u64,
    expected_ino: u64,
) -> Result<OwnedFd, Error> {
    let sub_path = parent_path.join(sub_name);
    let Some((fd, _)) = open_existing_subdir_at(parent_fd, parent_path, sub_name)? else {
        return Err(IoError::at(&io::Error::from(rustix::io::Errno::NOENT), &sub_path).into());
    };
    let stat =
        rustix::fs::fstat(&fd).map_err(|err| IoError::at(&io::Error::from(err), &sub_path))?;
    if (stat.st_dev as u64, stat.st_ino as u64) != (expected_dev, expected_ino) {
        return Err(Error::io_message(format!(
            "directory replaced during read: {}",
            sub_path.display()
        )));
    }
    Ok(fd)
}

pub(super) fn open_existing_subdir_at(
    parent_fd: &OwnedFd,
    parent_path: &Path,
    sub_name: &str,
) -> Result<Option<(OwnedFd, PathBuf)>, Error> {
    let sub_path = parent_path.join(sub_name);
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    match rustix::fs::openat(parent_fd, sub_name, flags, Mode::empty()) {
        Ok(fd) => Ok(Some((fd, sub_path))),
        Err(rustix::io::Errno::NOENT) => Ok(None),
        Err(err) => Err(map_subdir_open_error(parent_fd, sub_name, err, &sub_path)),
    }
}

pub(super) fn open_existing_subdir_nofollow(
    parent_dir: &Path,
    sub_name: &str,
) -> Result<Option<(OwnedFd, PathBuf)>, Error> {
    let parent_fd = open_existing_dir_nofollow(parent_dir)?;
    open_existing_subdir_at(&parent_fd, parent_dir, sub_name)
}

pub(super) fn open_or_create_private_subdir_nofollow(
    parent_dir: &Path,
    sub_name: &str,
    failpoints: &Failpoints,
) -> Result<(OwnedFd, PathBuf), Error> {
    let parent_fd = open_existing_dir_nofollow(parent_dir)?;
    let (sub_fd, sub_path) = open_or_create_subdir_at(
        &parent_fd,
        parent_dir,
        sub_name,
        failpoints,
        map_subdir_open_error,
    )?;
    let stat =
        rustix::fs::fstat(&sub_fd).map_err(|err| IoError::at(&io::Error::from(err), &sub_path))?;
    if (stat.st_mode & 0o777) != 0o700 {
        rustix::fs::fchmod(&sub_fd, Mode::RWXU)
            .map_err(|err| IoError::at(&io::Error::from(err), &sub_path))?;
    }
    Ok((sub_fd, sub_path))
}

fn map_subdir_open_error(
    parent_fd: &OwnedFd,
    sub_name: &str,
    err: rustix::io::Errno,
    sub_path: &Path,
) -> Error {
    match err {
        rustix::io::Errno::LOOP => Error::io_message(format!(
            "refusing to follow symlink directory: {}",
            sub_path.display()
        )),
        rustix::io::Errno::NOTDIR => {
            if matches!(
                rustix::fs::statat(parent_fd, sub_name, AtFlags::SYMLINK_NOFOLLOW)
                    .map(|stat| FileType::from_raw_mode(stat.st_mode)),
                Ok(FileType::Symlink)
            ) {
                Error::io_message(format!(
                    "refusing to follow symlink directory: {}",
                    sub_path.display()
                ))
            } else {
                IoError::at(&io::Error::from(err), sub_path).into()
            }
        }
        other => IoError::at(&io::Error::from(other), sub_path).into(),
    }
}

pub(super) fn dir_entry_names_at(dir_fd: &OwnedFd, dir_path: &Path) -> Result<Vec<String>, Error> {
    let scan_fd = rustix::fs::openat(
        dir_fd,
        ".",
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|err| IoError::at(&io::Error::from(err), dir_path))?;
    let dir = Dir::new(scan_fd).map_err(|err| IoError::at(&io::Error::from(err), dir_path))?;
    let mut names = Vec::new();
    for entry in dir {
        let entry = entry.map_err(|err| IoError::at(&io::Error::from(err), dir_path))?;
        let Ok(name) = entry.file_name().to_str() else {
            continue;
        };
        if name == "." || name == ".." {
            continue;
        }
        names.push(name.to_owned());
    }
    names.sort();
    Ok(names)
}
