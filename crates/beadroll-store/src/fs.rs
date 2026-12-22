pub(crate) mod abandoned;
mod directory;
mod locked;
mod names;
mod pinned;
mod prepared;
pub(crate) mod temp;

pub use directory::{Unflushed, flush_parent};
pub(crate) use directory::{flush_dir, flush_up_to};
pub use locked::{LockCreate, LockIdentity, LockedFile, OwnerLock};
pub(crate) use names::{
    EntryPresence, ExactEntryCache, check_exact_directory, check_exact_entry, check_exact_leaf,
    check_real_directory, is_real_directory, reject_symlink_dir,
};
pub(crate) use pinned::{
    check_dir_writable, open_or_create_subdir_at, open_private_dir_nofollow, write_attempt_in_dir,
};
pub use prepared::{PreparedAtomic, prepare_atomic};

use std::ffi::OsStr;
use std::fs::{File, Metadata};
use std::io::{self, Read};
use std::os::fd::AsFd;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};

use beadroll_core::json::{self, Value};
use beadroll_git::IoError;
use rustix::fs::{Mode, OFlags};
use sha2::{Digest as _, Sha256};

use crate::error::Error;
use crate::failpoint::{Failpoints, Fired};
use crate::memo::FileKey;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Durability {
    Cache,
    Whole,
    Durable,
}

pub(crate) enum Naming<'a> {
    Now,
    Batch(&'a mut Unflushed),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileMode {
    Checkout,
    Private,
}

impl FileMode {
    pub const fn bits(self) -> u32 {
        match self {
            FileMode::Checkout => 0o666,
            FileMode::Private => 0o600,
        }
    }
}

/// Gives an open file of the store mode 0600, whatever the umask made of it.
pub(crate) fn enforce_private_file(file: &File, meta: &Metadata, path: &Path) -> Result<(), Error> {
    if meta.mode() & 0o777 != 0o600 {
        rustix::fs::fchmod(file, Mode::RUSR | Mode::WUSR)
            .map_err(|err| IoError::at(&io::Error::from(err), path))?;
    }
    Ok(())
}

/// `enforce_private_file` for an open folder, whose mode is 0700.
pub(crate) fn enforce_private_dir(dir: impl AsFd) -> rustix::io::Result<()> {
    if rustix::fs::fstat(&dir)?.st_mode & 0o777 != 0o700 {
        rustix::fs::fchmod(&dir, Mode::RWXU)?;
    }
    Ok(())
}

pub fn private_dirs(path: &Path, failpoints: &Failpoints) -> Result<(), Error> {
    directory::made_dirs(path, 0o700, failpoints)
}

pub fn private_dir(path: &Path, failpoints: &Failpoints) -> Result<(), Error> {
    private_dirs(path, failpoints)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
        .map_err(|e| IoError::at(&e, path).into())
}

pub fn write_atomic(
    path: &Path,
    data: &[u8],
    file_mode: FileMode,
    failpoints: &Failpoints,
) -> Result<(), Error> {
    write_atomic_parts(path, &[data], file_mode, failpoints)
}

pub(crate) fn write_atomic_parts(
    path: &Path,
    parts: &[&[u8]],
    file_mode: FileMode,
    failpoints: &Failpoints,
) -> Result<(), Error> {
    written_whole(
        path,
        parts,
        file_mode,
        Durability::Durable,
        Naming::Now,
        failpoints,
    )
    .map(drop)
}

pub fn write_atomic_unflushed(
    path: &Path,
    data: &[u8],
    unflushed: &mut Unflushed,
    failpoints: &Failpoints,
) -> Result<(), Error> {
    written_whole(
        path,
        &[data],
        FileMode::Private,
        Durability::Durable,
        Naming::Batch(unflushed),
        failpoints,
    )
    .map(drop)
}

pub(crate) fn write_atomic_keyed(
    path: &Path,
    data: &[u8],
    failpoints: &Failpoints,
) -> Result<Option<FileKey>, Error> {
    let file = written_whole(
        path,
        &[data],
        FileMode::Private,
        Durability::Durable,
        Naming::Now,
        failpoints,
    )?;
    Ok(file.metadata().ok().as_ref().and_then(FileKey::of_meta))
}

pub(crate) fn write_cache_parts(
    path: &Path,
    parts: &[&[u8]],
    failpoints: &Failpoints,
) -> Result<(), Error> {
    // Un-fsynced atomic rename: caches are checksummed and rebuilt from journals on mismatch.
    written_whole(
        path,
        parts,
        FileMode::Private,
        Durability::Cache,
        Naming::Now,
        failpoints,
    )
    .map(drop)
}

pub(crate) fn write_cache_whole(
    path: &Path,
    data: &[u8],
    failpoints: &Failpoints,
) -> Result<(), Error> {
    written_whole(
        path,
        &[data],
        FileMode::Private,
        Durability::Whole,
        Naming::Now,
        failpoints,
    )
    .map(drop)
}

fn written_whole(
    path: &Path,
    parts: &[&[u8]],
    private: FileMode,
    durable: Durability,
    naming: Naming<'_>,
    failpoints: &Failpoints,
) -> Result<File, Error> {
    prepared::parts(path, parts, private, durable, failpoints)?.install_file(naming, failpoints)
}

pub(crate) fn short_sha256_hex16(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut hex16 = String::with_capacity(16);
    for byte in &digest[..8] {
        hex16.push(char::from(b"0123456789abcdef"[(byte >> 4) as usize]));
        hex16.push(char::from(b"0123456789abcdef"[(byte & 0x0f) as usize]));
    }
    hex16
}

pub(crate) fn flush_atomic(
    file: &File,
    path: &Path,
    failpoints: &Failpoints,
) -> Result<(), IoError> {
    if let Some(Fired::Errno(errno)) = failpoints.hit_path("atomic-flush", path) {
        return Err(IoError::at(&io::Error::from_raw_os_error(errno), path));
    }
    fsync(file, path)?;
    failpoints.hit_path("atomic-flushed", path);
    Ok(())
}

pub(crate) fn rename_atomic(
    target: &Path,
    failpoints: &Failpoints,
    rename: impl FnOnce() -> io::Result<()>,
) -> Result<(), IoError> {
    if let Some(Fired::Errno(errno)) = failpoints.hit_path("atomic-write", target) {
        return Err(IoError::at(&io::Error::from_raw_os_error(errno), target));
    }
    rename().map_err(|e| IoError::at(&e, target))?;
    failpoints.hit_path("atomic-written", target);
    Ok(())
}

pub(crate) fn fsync(file: &File, path: &Path) -> Result<(), IoError> {
    // Uses fsync(2), not F_FULLFSYNC.
    rustix::fs::fsync(file).map_err(|e| IoError::at(&io::Error::from(e), path))
}

pub(crate) fn if_present<T>(path: &Path, result: io::Result<T>) -> Result<Option<T>, Error> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(IoError::at(&error, path).into()),
    }
}

pub(crate) fn entry_type(path: &Path) -> Result<Option<std::fs::FileType>, Error> {
    Ok(if_present(path, std::fs::symlink_metadata(path))?.map(|meta| meta.file_type()))
}

pub(crate) fn sort_path_bytes(paths: &mut [PathBuf]) {
    paths.sort_unstable_by(|a, b| a.as_os_str().cmp(b.as_os_str()));
}

pub fn dir_entries(folder: &Path) -> Result<Vec<PathBuf>, Error> {
    let Some(entries) = if_present(folder, std::fs::read_dir(folder))? else {
        return Ok(Vec::new());
    };
    let mut paths = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| Error::Io(IoError::at(&e, folder)))?;
        paths.push(entry.path());
    }
    sort_path_bytes(&mut paths);
    Ok(paths)
}

pub fn glob_ending(folder: &Path, ending: &str) -> Vec<PathBuf> {
    if !folder.is_dir() {
        return Vec::new();
    }
    let Ok(entries) = std::fs::read_dir(folder) else {
        return Vec::new();
    };
    let mut paths: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .is_some_and(|name| name.as_bytes().ends_with(ending.as_bytes()))
        })
        .collect();
    sort_path_bytes(&mut paths);
    paths
}

pub fn has_suffix(path: &Path, suffix: &str) -> bool {
    let Some(name) = path.file_name() else {
        return false;
    };
    let name = name.as_bytes();
    name.len() > suffix.len() && name.ends_with(suffix.as_bytes())
}

pub fn read(path: &Path) -> Result<Vec<u8>, IoError> {
    std::fs::read(path).map_err(|e| IoError::at(&e, path))
}

pub(crate) fn read_keyed(path: &Path) -> io::Result<(Vec<u8>, Option<FileKey>)> {
    let file = File::open(path)?;
    let meta = file.metadata()?;
    read_file(file, meta)
}

pub(crate) fn open_for_read_at(dir_fd: impl AsFd, name: &OsStr) -> io::Result<File> {
    let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
    Ok(File::from(rustix::fs::openat(
        dir_fd,
        name,
        flags,
        Mode::empty(),
    )?))
}

pub(crate) fn open_regular_at(
    dir_fd: impl AsFd,
    name: impl AsRef<OsStr>,
    label: &str,
) -> io::Result<(File, Metadata)> {
    let file = open_for_read_at(dir_fd, name.as_ref())?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{label} is not a regular file"),
        ));
    }
    Ok((file, meta))
}

pub(crate) fn open_regular(path: &Path, label: &str) -> io::Result<(File, Metadata)> {
    open_regular_at(rustix::fs::CWD, path, label)
}

pub(crate) fn read_ahead(path: &Path, limit: u64) -> Option<(Vec<u8>, Option<FileKey>)> {
    let (file, meta) = open_regular(path, "journal entry").ok()?;
    if meta.len() > limit {
        return None;
    }
    read_file(file, meta).ok()
}

fn read_file(file: File, meta: Metadata) -> io::Result<(Vec<u8>, Option<FileKey>)> {
    let data = read_up_to(file, meta.len())?;
    let key = FileKey::of_meta(&meta).map(|key| key.up_to(data.len() as u64));
    Ok((data, key))
}

pub(crate) fn read_keyed_regular(path: &Path) -> io::Result<(Vec<u8>, Option<FileKey>)> {
    let (file, meta) = open_regular(path, "cache entry")?;
    read_file(file, meta)
}

fn read_up_to(from: impl Read, len: u64) -> io::Result<Vec<u8>> {
    let mut data = Vec::new();
    usize::try_from(len)
        .ok()
        .and_then(|len| data.try_reserve_exact(len).ok())
        .ok_or_else(|| io::Error::from(io::ErrorKind::OutOfMemory))?;
    from.take(len).read_to_end(&mut data)?;
    Ok(data)
}

pub(crate) fn content_sum(bytes: &[u8]) -> beadroll_core::projection::ContentSum {
    beadroll_core::projection::sum(bytes)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Unreadable {
    Missing,
    Other(String),
}

pub fn read_json_text(path: &Path) -> Result<Value, Unreadable> {
    let data = match std::fs::read(path) {
        Ok(data) => data,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Err(Unreadable::Missing),
        Err(error) => return Err(Unreadable::Other(os_error_str(&error, path))),
    };
    json_text(&data).map_err(Unreadable::Other)
}

pub(crate) fn read_json_keyed<T>(
    path: &Path,
    parse: impl FnOnce(&[u8]) -> Result<T, String>,
) -> (Result<T, Unreadable>, Option<FileKey>) {
    match read_keyed(path) {
        Ok((data, key)) => {
            let read = match std::str::from_utf8(&data) {
                Ok(_) => parse(&data),
                Err(error) => Err(utf8_error(&data, &error)),
            };
            (read.map_err(Unreadable::Other), key)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => (Err(Unreadable::Missing), None),
        Err(error) => (Err(Unreadable::Other(os_error_str(&error, path))), None),
    }
}

pub fn json_text(data: &[u8]) -> Result<Value, String> {
    if let Err(error) = std::str::from_utf8(data) {
        return Err(utf8_error(data, &error));
    }
    json::parse(data)
        .map(|parsed| parsed.value)
        .map_err(|error| error.to_string())
}

fn os_error_str(error: &io::Error, path: &Path) -> String {
    format!("{}: {}", beadroll_git::strerror(error), path.display())
}

fn utf8_error(data: &[u8], error: &std::str::Utf8Error) -> String {
    let start = error.valid_up_to();
    let (end, reason) = match error.error_len() {
        None => (data.len(), "unexpected end of data"),
        Some(len) => {
            let first = data.get(start).copied().unwrap_or_default();
            let starts = matches!(first, 0xC2..=0xF4);
            let reason = if starts {
                "invalid continuation byte"
            } else {
                "invalid start byte"
            };
            (start + len, reason)
        }
    };
    if end - start == 1 {
        let byte = data.get(start).copied().unwrap_or_default();
        format!("'utf-8' codec can't decode byte 0x{byte:02x} in position {start}: {reason}")
    } else {
        format!(
            "'utf-8' codec can't decode bytes in position {start}-{}: {reason}",
            end - 1
        )
    }
}

#[cfg(test)]
mod tests;
