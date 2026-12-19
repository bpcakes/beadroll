use std::ffi::OsStr;
use std::io;
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};

use beadroll_core::board::is_valid_board_handle;
use beadroll_core::id::ReplicaId;
use beadroll_core::json::{Int, Object, Value};
use beadroll_git::IoError;
use rustix::fs::{AtFlags, FileType, Mode, OFlags};

pub(super) use super::dir_io::{
    dir_entry_names_at, open_existing_dir_if_present, open_existing_dir_nofollow,
    open_existing_subdir_at, open_existing_subdir_nofollow, open_or_create_private_subdir_nofollow,
    open_pinned_regular_at, open_verified_subdir_at, read_regular_json, read_regular_json_at,
};
use crate::error::Error;
use crate::failpoint::Failpoints;
use crate::fs::temp::{TempFile, TempName, write_parts};
use crate::fs::{Durability, dir_entries, flush_dir};

pub(super) const MAX_BOARD_BINDING_BYTES: u64 = 64 * 1024;
pub(super) const MAX_REGISTRY_BYTES: u64 = 1024 * 1024;
pub(super) const MAX_BOARD_META_BYTES: u64 = 64 * 1024 * 1024;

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

pub(super) fn require_replica(obj: &Object, key: &str, path: &Path) -> Result<ReplicaId, Error> {
    let raw = require_str(obj, key, path)?;
    ReplicaId::parse(raw)
        .ok_or_else(|| Error::Config(format!("{}: invalid {key} {raw:?}", path.display())))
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

#[derive(Debug)]
#[must_use = "commit or drop PreparedBoardFile"]
pub(super) struct PreparedBoardFile {
    temp: TempFile<OwnedFd>,
    dir_path: PathBuf,
    target_path: PathBuf,
}

#[derive(Debug)]
#[must_use = "flush CommittedBoardFile to persist directory entry"]
pub(super) struct CommittedBoardFile(PreparedBoardFile);

impl PreparedBoardFile {
    pub(super) fn prepare(
        dir: &Path,
        file_name: &str,
        data: &[u8],
        max_bytes: u64,
        failpoints: &Failpoints,
    ) -> Result<Self, Error> {
        let dir_fd = open_existing_dir_nofollow(dir)?;
        Self::prepare_in_dir(
            dir_fd,
            dir,
            file_name,
            &[data],
            Some(max_bytes),
            Durability::Durable,
            failpoints,
        )
    }

    fn prepare_in_dir(
        dir_fd: OwnedFd,
        dir: &Path,
        file_name: &str,
        parts: &[&[u8]],
        max_bytes: Option<u64>,
        durability: Durability,
        failpoints: &Failpoints,
    ) -> Result<Self, Error> {
        let target_path = dir.join(file_name);
        if let Some(limit) = max_bytes {
            let total: u64 = parts
                .iter()
                .fold(0u64, |acc, part| acc.saturating_add(part.len() as u64));
            if total > limit {
                return Err(Error::Config(format!(
                    "{} exceeds maximum size of {limit} bytes",
                    target_path.display()
                )));
            }
        }
        regular_file_exists_at(&dir_fd, file_name, &target_path, "target")?;
        let (file, temp) = TempFile::create_private(
            dir_fd,
            Path::new(file_name),
            &target_path,
            TempName::Sequenced,
        )?;
        write_parts(&file, &target_path, parts, durability, failpoints)?;
        Ok(Self {
            temp,
            dir_path: dir.to_path_buf(),
            target_path,
        })
    }

    pub(super) fn commit_rename(
        mut self,
        failpoints: &Failpoints,
    ) -> Result<CommittedBoardFile, Error> {
        let target = self.target_path.file_name().unwrap_or_default();
        self.temp
            .install(Path::new(target), &self.target_path, failpoints)?;
        Ok(CommittedBoardFile(self))
    }
}

impl CommittedBoardFile {
    pub(super) fn flush(self, failpoints: &Failpoints) -> Result<(), Error> {
        let file = self.0;
        flush_dir(
            &file.dir_path,
            Some(&file.temp.dir),
            &file.target_path,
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

pub(super) fn write_existing_atomic_in_dir(
    dir_fd: OwnedFd,
    dir: &Path,
    file_name: &str,
    data: &[u8],
    max_bytes: u64,
    failpoints: &Failpoints,
) -> Result<(), Error> {
    let prepared = PreparedBoardFile::prepare_in_dir(
        dir_fd,
        dir,
        file_name,
        &[data],
        Some(max_bytes),
        Durability::Durable,
        failpoints,
    )?;
    let committed = prepared.commit_rename(failpoints)?;
    committed.flush(failpoints)
}

pub(super) fn write_existing_cache_parts_in_dir(
    dir_fd: &OwnedFd,
    dir: &Path,
    file_name: &str,
    parts: &[&[u8]],
    failpoints: &Failpoints,
) -> Result<(), Error> {
    let dup_fd = rustix::fs::openat(
        dir_fd,
        ".",
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|err| IoError::at(&io::Error::from(err), dir))?;
    let prepared = PreparedBoardFile::prepare_in_dir(
        dup_fd,
        dir,
        file_name,
        parts,
        None,
        Durability::Cache,
        failpoints,
    )?;
    let _committed = prepared.commit_rename(failpoints)?;
    Ok(())
}

/// Atomically replace a disposable board cache file without fsyncing the file or directory.
/// Rejects symlink directories and non-regular targets.
pub(super) fn write_existing_cache_parts(
    dir: &Path,
    file_name: &str,
    parts: &[&[u8]],
    failpoints: &Failpoints,
) -> Result<(), Error> {
    let dir_fd = open_existing_dir_nofollow(dir)?;
    write_existing_cache_parts_in_dir(&dir_fd, dir, file_name, parts, failpoints)
}

pub(super) fn regular_file_exists(dir: &Path, file_name: &str, label: &str) -> Result<bool, Error> {
    let dir_fd = open_existing_dir_nofollow(dir)?;
    regular_file_exists_at(&dir_fd, file_name, &dir.join(file_name), label)
}

fn regular_file_exists_at(
    dir_fd: &OwnedFd,
    file_name: &str,
    path: &Path,
    label: &str,
) -> Result<bool, Error> {
    match rustix::fs::statat(dir_fd, file_name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) if FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile => Ok(true),
        Ok(_) => Err(IoError::at(
            &io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{label} is not a regular file"),
            ),
            path,
        )
        .into()),
        Err(rustix::io::Errno::NOENT) => Ok(false),
        Err(err) => Err(IoError::at(&io::Error::from(err), path).into()),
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::failpoints;

    #[test]
    fn prepared_files_commit_and_clean_up_in_the_pinned_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("store");
        let moved = tmp.path().join("moved");
        std::fs::create_dir(&dir).unwrap();
        let none = Failpoints::none();
        let prepare =
            |data: &[u8]| PreparedBoardFile::prepare(&dir, "meta.json", data, 32, &none).unwrap();
        let first = prepare(b"one");
        let second = prepare(b"two");
        std::fs::rename(&dir, &moved).unwrap();
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("meta.json"), b"unrelated").unwrap();
        first.commit_rename(&none).unwrap().flush(&none).unwrap();
        let fault = failpoints("atomic-write:meta.json=errno(EIO)");
        assert!(second.commit_rename(&fault).is_err());
        assert_eq!(std::fs::read(moved.join("meta.json")).unwrap(), b"one");
        assert_eq!(std::fs::read(dir.join("meta.json")).unwrap(), b"unrelated");
        assert_eq!(dir_entries(&moved).unwrap(), [moved.join("meta.json")]);
    }
}
