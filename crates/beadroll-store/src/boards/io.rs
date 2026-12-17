use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, Read as _, Write as _};
use std::os::fd::OwnedFd;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use beadroll_core::board::is_valid_board_handle;
use beadroll_core::json::{self, Int, Object, Value};
use beadroll_git::IoError;
use rustix::fs::{AtFlags, FileType, Mode, OFlags};

use crate::error::Error;
use crate::failpoint::Failpoints;
use crate::fs::{dir_entries, flush_atomic, flush_dir, rename_atomic};

pub(super) const MAX_BOARD_BINDING_BYTES: u64 = 64 * 1024;
pub(super) const MAX_REGISTRY_BYTES: u64 = 1024 * 1024;
pub(super) const MAX_BOARD_META_BYTES: u64 = 64 * 1024 * 1024;

static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

pub(super) fn is_hex16(text: &str) -> bool {
    text.len() == 16 && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub(super) fn has_control(text: &str) -> bool {
    text.chars()
        .any(|ch| ch.is_control() || matches!(ch, '\u{80}'..='\u{9f}'))
}

pub(super) fn validate_handle_text(handle: &str, context: &str) -> Result<(), Error> {
    if !is_valid_board_handle(handle) {
        return Err(Error::Config(format!(
            "{context}: invalid board handle {handle:?}"
        )));
    }
    Ok(())
}

pub(super) fn encode_u64(value: u64) -> Value {
    Value::Int(Int::from_u64(value))
}

pub(super) fn require_str<'a>(obj: &'a Object, key: &str, path: &Path) -> Result<&'a str, Error> {
    obj.get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| Error::Config(format!("{}: missing or invalid `{key}`", path.display())))
}

pub(super) fn optional_str(obj: &Object, key: &str, path: &Path) -> Result<Option<String>, Error> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Str(text)) => Ok(Some(text.clone())),
        Some(_) => Err(Error::Config(format!(
            "{}: `{key}` must be a string or null",
            path.display()
        ))),
    }
}

pub(super) fn require_u64(obj: &Object, key: &str, path: &Path) -> Result<u64, Error> {
    match obj.get(key) {
        Some(Value::Int(int)) => u64::try_from(int.as_i128())
            .map_err(|_| Error::Config(format!("{}: `{key}` must be a u64", path.display()))),
        _ => Err(Error::Config(format!(
            "{}: missing or invalid `{key}`",
            path.display()
        ))),
    }
}

pub(super) fn open_existing_dir_nofollow(dir: &Path) -> Result<OwnedFd, Error> {
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    rustix::fs::open(dir, flags, Mode::empty()).map_err(|err| match err {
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
    })
}

pub(super) fn read_regular_json(path: &Path, max_bytes: u64) -> Result<Option<Object>, Error> {
    let file = match rustix::fs::open(
        path,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
        Mode::empty(),
    ) {
        Ok(fd) => File::from(fd),
        Err(rustix::io::Errno::NOENT) => return Ok(None),
        Err(error) => return Err(IoError::at(&io::Error::from(error), path).into()),
    };
    let meta = file.metadata().map_err(|err| IoError::at(&err, path))?;
    if !meta.file_type().is_file() {
        return Err(IoError::at(
            &io::Error::new(io::ErrorKind::InvalidInput, "not a regular file"),
            path,
        )
        .into());
    }
    if meta.len() > max_bytes {
        return Err(Error::Config(format!(
            "{} exceeds maximum size of {max_bytes} bytes",
            path.display()
        )));
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|err| IoError::at(&err, path))?;
    if bytes.len() as u64 > max_bytes {
        return Err(Error::Config(format!(
            "{} exceeds maximum size of {max_bytes} bytes",
            path.display()
        )));
    }
    if std::str::from_utf8(&bytes).is_err() {
        return Err(Error::Config(format!(
            "{} is not valid UTF-8",
            path.display()
        )));
    }
    let parsed = json::parse_strict(&bytes)
        .map_err(|err| Error::Config(format!("{}: {err}", path.display())))?;
    match parsed.value {
        Value::Object(obj) => Ok(Some(*obj)),
        _ => Err(Error::Config(format!(
            "{} must hold a JSON object",
            path.display()
        ))),
    }
}

#[derive(Debug)]
#[must_use = "commit or drop PreparedBoardFile"]
pub(super) struct PreparedBoardFile {
    dir_fd: Option<OwnedFd>,
    dir_path: PathBuf,
    file_name: String,
    target_path: PathBuf,
    tmp_name: String,
}

#[derive(Debug)]
#[must_use = "flush CommittedBoardFile to persist directory entry"]
pub(super) struct CommittedBoardFile {
    dir_fd: OwnedFd,
    dir_path: PathBuf,
    target_path: PathBuf,
}

impl PreparedBoardFile {
    pub(super) fn prepare(
        dir: &Path,
        file_name: &str,
        data: &[u8],
        max_bytes: u64,
        failpoints: &Failpoints,
    ) -> Result<Self, Error> {
        let target_path = dir.join(file_name);
        if data.len() as u64 > max_bytes {
            return Err(Error::Config(format!(
                "{} exceeds maximum size of {max_bytes} bytes",
                target_path.display()
            )));
        }
        let dir_fd = open_existing_dir_nofollow(dir)?;
        match rustix::fs::statat(&dir_fd, file_name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) if FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile => {}
            Ok(_) => {
                return Err(IoError::at(
                    &io::Error::new(io::ErrorKind::InvalidInput, "target is not a regular file"),
                    &target_path,
                )
                .into());
            }
            Err(rustix::io::Errno::NOENT) => {}
            Err(err) => return Err(IoError::at(&io::Error::from(err), &target_path).into()),
        }
        let pid = std::process::id();
        let flags =
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let (mut tmp_file, tmp_name) = {
            let mut opened = None;
            for _ in 0..64 {
                let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
                let candidate = format!(".{file_name}.{pid}-{seq}.tmp");
                let tmp_path = dir.join(&candidate);
                match rustix::fs::openat(&dir_fd, &candidate, flags, Mode::RUSR | Mode::WUSR) {
                    Ok(fd) => {
                        opened = Some((File::from(fd), candidate));
                        break;
                    }
                    Err(rustix::io::Errno::EXIST) => continue,
                    Err(err) => return Err(IoError::at(&io::Error::from(err), &tmp_path).into()),
                }
            }
            opened.ok_or_else(|| {
                Error::io_message(format!(
                    "could not allocate temporary file in {}",
                    dir.display()
                ))
            })?
        };
        let prepared = Self {
            dir_fd: Some(dir_fd),
            dir_path: dir.to_path_buf(),
            file_name: file_name.to_owned(),
            target_path,
            tmp_name,
        };
        let meta = tmp_file
            .metadata()
            .map_err(|err| IoError::at(&err, &prepared.target_path))?;
        if (meta.mode() & 0o777) != 0o600 {
            rustix::fs::fchmod(&tmp_file, Mode::RUSR | Mode::WUSR)
                .map_err(|err| IoError::at(&io::Error::from(err), &prepared.target_path))?;
        }
        tmp_file
            .write_all(data)
            .map_err(|err| IoError::at(&err, &prepared.target_path))?;
        flush_atomic(&tmp_file, &prepared.target_path, failpoints)?;
        drop(tmp_file);
        Ok(prepared)
    }

    pub(super) fn commit_rename(
        mut self,
        failpoints: &Failpoints,
    ) -> Result<CommittedBoardFile, Error> {
        let Some(dir_fd) = self.dir_fd.as_ref() else {
            return Err(Error::io_message(format!(
                "prepared board file already consumed: {}",
                self.target_path.display()
            )));
        };
        rename_atomic(&self.target_path, failpoints, || {
            rustix::fs::renameat(dir_fd, &self.tmp_name, dir_fd, &self.file_name)?;
            Ok(())
        })?;
        let Some(dir_fd) = self.dir_fd.take() else {
            return Err(Error::io_message(format!(
                "prepared board file missing directory descriptor: {}",
                self.target_path.display()
            )));
        };
        let dir_path = std::mem::take(&mut self.dir_path);
        let target_path = std::mem::take(&mut self.target_path);
        Ok(CommittedBoardFile {
            dir_fd,
            dir_path,
            target_path,
        })
    }
}

impl Drop for PreparedBoardFile {
    fn drop(&mut self) {
        if let Some(dir_fd) = self.dir_fd.as_ref() {
            let _ = rustix::fs::unlinkat(dir_fd, &self.tmp_name, AtFlags::empty());
        }
    }
}

impl CommittedBoardFile {
    pub(super) fn flush(self, failpoints: &Failpoints) -> Result<(), Error> {
        flush_dir(
            &self.dir_path,
            Some(&self.dir_fd),
            &self.target_path,
            failpoints,
        )
    }
}

pub(super) fn write_existing_atomic(
    dir: &Path,
    file_name: &str,
    data: &[u8],
    max_bytes: u64,
    failpoints: &Failpoints,
) -> Result<(), Error> {
    let prepared = PreparedBoardFile::prepare(dir, file_name, data, max_bytes, failpoints)?;
    let committed = prepared.commit_rename(failpoints)?;
    committed.flush(failpoints)
}

/// Atomically replace a disposable board cache file without fsyncing the file or directory.
/// Rejects symlink directories and non-regular targets.
pub(super) fn write_existing_cache_parts(
    dir: &Path,
    file_name: &str,
    parts: &[&[u8]],
    failpoints: &Failpoints,
) -> Result<(), Error> {
    let target_path = dir.join(file_name);
    let dir_fd = open_existing_dir_nofollow(dir)?;
    match rustix::fs::statat(&dir_fd, file_name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) if FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile => {}
        Ok(_) => {
            return Err(IoError::at(
                &io::Error::new(io::ErrorKind::InvalidInput, "target is not a regular file"),
                &target_path,
            )
            .into());
        }
        Err(rustix::io::Errno::NOENT) => {}
        Err(err) => return Err(IoError::at(&io::Error::from(err), &target_path).into()),
    }
    let pid = std::process::id();
    let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let (mut tmp_file, tmp_name) = {
        let mut opened = None;
        for _ in 0..64 {
            let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let candidate = format!(".{file_name}.{pid}-{seq}.tmp");
            let tmp_path = dir.join(&candidate);
            match rustix::fs::openat(&dir_fd, &candidate, flags, Mode::RUSR | Mode::WUSR) {
                Ok(fd) => {
                    opened = Some((File::from(fd), candidate));
                    break;
                }
                Err(rustix::io::Errno::EXIST) => continue,
                Err(err) => return Err(IoError::at(&io::Error::from(err), &tmp_path).into()),
            }
        }
        opened.ok_or_else(|| {
            Error::io_message(format!(
                "could not allocate temporary cache file in {}",
                dir.display()
            ))
        })?
    };
    let prepared = PreparedBoardFile {
        dir_fd: Some(dir_fd),
        dir_path: dir.to_path_buf(),
        file_name: file_name.to_owned(),
        target_path,
        tmp_name,
    };
    let meta = tmp_file
        .metadata()
        .map_err(|err| IoError::at(&err, &prepared.target_path))?;
    if (meta.mode() & 0o777) != 0o600 {
        rustix::fs::fchmod(&tmp_file, Mode::RUSR | Mode::WUSR)
            .map_err(|err| IoError::at(&io::Error::from(err), &prepared.target_path))?;
    }
    for part in parts {
        tmp_file
            .write_all(part)
            .map_err(|err| IoError::at(&err, &prepared.target_path))?;
    }
    drop(tmp_file);
    let _committed = prepared.commit_rename(failpoints)?;
    Ok(())
}

pub(super) fn regular_file_exists(dir: &Path, file_name: &str) -> Result<bool, Error> {
    let dir_fd = open_existing_dir_nofollow(dir)?;
    let path = dir.join(file_name);
    match rustix::fs::statat(&dir_fd, file_name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) if FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile => Ok(true),
        Ok(_) => Err(IoError::at(
            &io::Error::new(io::ErrorKind::InvalidInput, "target is not a regular file"),
            &path,
        )
        .into()),
        Err(rustix::io::Errno::NOENT) => Ok(false),
        Err(err) => Err(IoError::at(&io::Error::from(err), &path).into()),
    }
}

pub(super) fn flush_existing_dir(
    dir: &Path,
    file_name: &str,
    failpoints: &Failpoints,
) -> Result<(), Error> {
    let dir_fd = open_existing_dir_nofollow(dir)?;
    let path = dir.join(file_name);
    flush_dir(dir, Some(&dir_fd), &path, failpoints)
}

pub(super) fn remove_existing_atomic(
    dir: &Path,
    file_name: &str,
    failpoints: &Failpoints,
) -> Result<(), Error> {
    let dir_fd = open_existing_dir_nofollow(dir)?;
    let path = dir.join(file_name);
    match rustix::fs::unlinkat(&dir_fd, file_name, AtFlags::empty()) {
        Ok(()) => flush_dir(dir, Some(&dir_fd), &path, failpoints),
        Err(rustix::io::Errno::NOENT) => Ok(()),
        Err(err) => Err(IoError::at(&io::Error::from(err), &path).into()),
    }
}

pub(super) fn remove_children_except(dir: &Path, keep_name: &OsStr) {
    let Ok(entries) = dir_entries(dir) else {
        return;
    };
    for entry in entries {
        if entry.file_name() == Some(keep_name) {
            continue;
        }
        let Ok(meta) = std::fs::symlink_metadata(&entry) else {
            continue;
        };
        if meta.file_type().is_dir() {
            let _ = std::fs::remove_dir_all(&entry);
        } else {
            let _ = std::fs::remove_file(&entry);
        }
    }
}
