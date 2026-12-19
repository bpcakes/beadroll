use std::ffi::{OsStr, OsString};
use std::io::{self, Write as _};
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

use beadroll_git::{Cancel, Deadline, Env, IoError, realpath};
use rustix::fs::{AtFlags, FileType, Mode, OFlags, fstat, openat, statat};

use super::dir_io::{open_pinned_regular_at, read_bounded_regular_at};
use crate::error::Error;
use crate::failpoint::Failpoints;
use crate::fs::temp::{TempFile, TempName};
use crate::fs::{LockIdentity, LockedFile, fsync};
use crate::memo::FileKey;

const MAX_ANCESTOR_STEPS: usize = 256;

#[derive(Debug)]
pub struct PinnedCursorDir {
    dir_fd: OwnedFd,
    dir_path: PathBuf,
    file_name: OsString,
    lock_name: OsString,
    display_path: PathBuf,
    bead_home: PathBuf,
    canonical_home: PathBuf,
}

#[derive(Debug)]
#[must_use = "dropping this guard releases the sibling lock"]
pub struct LockedCursorFile<'a> {
    cursor: &'a PinnedCursorDir,
    lock: LockedFile,
}

impl PinnedCursorDir {
    pub fn resolve(raw_path: &Path, caller_cwd: &Path, bead_home: PathBuf) -> Result<Self, Error> {
        if !caller_cwd.is_absolute() {
            return Err(Error::Config(
                "caller working directory must be absolute to resolve --cursor-file".to_owned(),
            ));
        }
        let joined = if raw_path.is_absolute() {
            raw_path.to_path_buf()
        } else {
            caller_cwd.join(raw_path)
        };
        let canonical = realpath(joined.as_os_str(), Path::new("/"));
        let Some(parent) = canonical.parent() else {
            return Err(Error::Validation(
                "--cursor-file must name a file path".to_owned(),
            ));
        };
        let Some(file_name) = canonical.file_name().map(OsStr::to_os_string) else {
            return Err(Error::Validation(
                "--cursor-file must name a file path".to_owned(),
            ));
        };
        if file_name.as_bytes().is_empty()
            || file_name.as_bytes() == b"."
            || file_name.as_bytes() == b".."
            || file_name.as_bytes().contains(&b'/')
        {
            return Err(Error::Validation(
                "--cursor-file must name a regular file".to_owned(),
            ));
        }

        let canonical_home = realpath(bead_home.as_os_str(), Path::new("/"));
        reject_lexical_inside_home(&canonical, &canonical_home, "--cursor-file")?;

        let dir_fd = open_parent_dir(parent)?;
        reject_dir_inside_home(&dir_fd, parent, &bead_home, &canonical_home)?;
        check_regular_or_absent(&dir_fd, &file_name, &canonical, "--cursor-file")?;

        let lock_name = sibling_lock_name(&file_name);
        let lock_display = parent.join(&lock_name);
        let canonical_lock = realpath(lock_display.as_os_str(), Path::new("/"));
        reject_lexical_inside_home(&canonical_lock, &canonical_home, "--cursor-file lock")?;
        check_regular_or_absent(&dir_fd, &lock_name, &lock_display, "--cursor-file lock")?;

        Ok(Self {
            dir_fd,
            dir_path: parent.to_path_buf(),
            file_name,
            lock_name,
            display_path: canonical,
            bead_home,
            canonical_home,
        })
    }

    pub fn display_path(&self) -> &Path {
        &self.display_path
    }

    fn check_location(&self) -> Result<(), Error> {
        reject_dir_inside_home(
            &self.dir_fd,
            &self.dir_path,
            &self.bead_home,
            &self.canonical_home,
        )
    }

    pub fn lock_sibling(
        &self,
        deadline: Deadline,
        cancel: Option<&Cancel>,
    ) -> Result<LockedCursorFile<'_>, Error> {
        let lock_path = self.dir_path.join(&self.lock_name);
        let lock = LockedFile::open_sibling_until(
            &self.dir_fd,
            &self.lock_name,
            &lock_path,
            deadline,
            cancel,
            || self.check_location(),
        )?;
        self.check_location()?;
        Ok(LockedCursorFile { cursor: self, lock })
    }
}

impl LockedCursorFile<'_> {
    fn verify(&self) -> Result<(), Error> {
        let dir = self.cursor;
        let lock_path = dir.dir_path.join(&dir.lock_name);
        if self
            .lock
            .verify_at(&dir.dir_fd, &dir.lock_name, &lock_path)?
            != LockIdentity::Valid
        {
            return Err(Error::io_message(format!(
                "--cursor-file lock was unlinked or replaced: {}",
                lock_path.display()
            )));
        }
        dir.check_location()
    }

    pub fn read(&self, max_bytes: usize) -> Result<Option<Vec<u8>>, Error> {
        self.verify()?;
        let cursor = self.cursor;
        let path = &cursor.display_path;
        read_bounded_regular_at(
            &cursor.dir_fd,
            &cursor.file_name,
            path,
            max_bytes as u64,
            || {
                Error::Validation(format!(
                    "--cursor-file must be a regular file: {}",
                    path.display()
                ))
            },
            || {
                Error::Config(format!(
                    "{}: wait cursor file exceeds maximum size of {max_bytes} bytes",
                    path.display()
                ))
            },
        )
    }

    pub fn matches(&self, key: &FileKey) -> bool {
        self.verify().is_ok()
            && open_pinned_regular_at(&self.cursor.dir_fd, &self.cursor.file_name)
                .and_then(|file| file.metadata())
                .is_ok_and(|meta| FileKey::of_meta(&meta).as_ref() == Some(key))
    }

    fn verify_target(&self) -> Result<(), Error> {
        self.verify()?;
        check_regular_or_absent(
            &self.cursor.dir_fd,
            &self.cursor.file_name,
            &self.cursor.display_path,
            "--cursor-file",
        )
    }

    pub fn write_atomic(
        &self,
        bytes: &[u8],
        failpoints: &Failpoints,
        batch_limits: Option<&Env>,
    ) -> Result<Option<FileKey>, Error> {
        self.verify_target()?;
        let cursor = self.cursor;
        let name = Path::new(&cursor.file_name);
        let (mut file, mut tmp) = TempFile::create_private(
            &cursor.dir_fd,
            name,
            &cursor.display_path,
            TempName::Sequenced,
        )?;
        let tmp_path = cursor.dir_path.join(&tmp.path);
        file.write_all(bytes)
            .map_err(|err| IoError::at(&err, &tmp_path))?;
        fsync(&file, &tmp_path)?;
        let file_key = || file.metadata().ok().as_ref().and_then(FileKey::of_meta);
        let prepared = file_key();

        failpoints.hit("wait.cursor.before-rename");
        self.verify_target()?;
        if let Some(limits) = batch_limits {
            limits.check()?;
        }
        tmp.rename(name)
            .map_err(|err| IoError::at(&err, &cursor.display_path))?;
        // Rename may change ctime. Capture the installed inode before any later writer can
        // supply a key for bytes other than the ones this caller encoded.
        let installed = file_key().filter(|key| {
            key.byte_len() == bytes.len() as u64
                && prepared.is_some_and(|prior| prior.written() == key.written())
        });
        drop(file);
        failpoints.hit("wait.cursor.after-rename");
        rustix::fs::fsync(&cursor.dir_fd)
            .map_err(|err| IoError::at(&io::Error::from(err), &cursor.dir_path))?;
        Ok(installed)
    }
}

fn open_parent_dir(parent: &Path) -> Result<OwnedFd, Error> {
    match rustix::fs::open(
        parent,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => Ok(fd),
        Err(rustix::io::Errno::NOTDIR) => Err(Error::Validation(format!(
            "--cursor-file parent is not a directory: {}",
            parent.display()
        ))),
        Err(err) => Err(IoError::at(&io::Error::from(err), parent).into()),
    }
}

fn check_regular_or_absent(
    dir_fd: &OwnedFd,
    name: &OsStr,
    display: &Path,
    label: &str,
) -> Result<(), Error> {
    match statat(dir_fd, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(st) if FileType::from_raw_mode(st.st_mode) == FileType::RegularFile => Ok(()),
        Ok(_) => Err(Error::Validation(format!(
            "{label} must point to a regular file: {}",
            display.display()
        ))),
        Err(rustix::io::Errno::NOENT) => Ok(()),
        Err(err) => Err(IoError::at(&io::Error::from(err), display).into()),
    }
}

fn reject_lexical_inside_home(
    path: &Path,
    canonical_home: &Path,
    label: &str,
) -> Result<(), Error> {
    if path == canonical_home || path.starts_with(canonical_home) {
        return Err(Error::Validation(format!(
            "{label} must point outside BEAD_HOME ({})",
            canonical_home.display()
        )));
    }
    Ok(())
}

fn reject_dir_inside_home(
    dir_fd: &OwnedFd,
    dir_path: &Path,
    bead_home: &Path,
    canonical_home: &Path,
) -> Result<(), Error> {
    let home = match std::fs::metadata(bead_home) {
        Ok(meta) => (meta.dev(), meta.ino()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(IoError::at(&err, bead_home).into()),
    };
    let root = std::fs::metadata("/").map_err(|err| IoError::at(&err, Path::new("/")))?;
    let root = (root.dev(), root.ino());
    let at_dir = |err| IoError::at(&io::Error::from(err), dir_path);
    let st = fstat(dir_fd).map_err(at_dir)?;
    let mut current = (st.st_dev as u64, st.st_ino as u64);
    let mut base = None;
    let mut via = PathBuf::new();
    for step in 1..=MAX_ANCESTOR_STEPS + 1 {
        if current == home {
            return Err(Error::Validation(format!(
                "--cursor-file must point outside BEAD_HOME ({})",
                canonical_home.display()
            )));
        }
        if step > MAX_ANCESTOR_STEPS && current != root {
            break;
        }
        via.push("..");
        let from = base.as_ref().unwrap_or(dir_fd);
        // Keep relative lookups short on deep walks. Search-only directories allow statat
        // even when we cannot pin a closer ancestor for the next group of lookups.
        let st = if step % 8 == 0
            && let Ok(next) = openat(
                from,
                &via,
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
                Mode::empty(),
            ) {
            let st = fstat(&next).map_err(at_dir)?;
            via.clear();
            base = Some(next);
            st
        } else {
            statat(from, &via, AtFlags::SYMLINK_NOFOLLOW).map_err(at_dir)?
        };
        let parent = (st.st_dev as u64, st.st_ino as u64);
        // A bind mount of / can have a different parent.
        if current == root && parent == root {
            return Ok(());
        }
        current = parent;
    }
    Err(Error::Validation(format!(
        "cannot verify --cursor-file is outside BEAD_HOME within {MAX_ANCESTOR_STEPS} ancestors: {}",
        dir_path.display()
    )))
}

// Existing wait processes must agree on the same lock even for long, non-UTF-8 paths.
fn sibling_lock_name(file_name: &OsStr) -> OsString {
    let bytes = file_name.as_bytes();
    if bytes.len() <= 200 {
        let mut raw = b".".to_vec();
        raw.extend_from_slice(bytes);
        raw.extend_from_slice(b".lock");
        return OsString::from(OsStr::from_bytes(&raw));
    }
    let hash = fnv1a_128(bytes);
    OsString::from(format!(".bead-wait-{hash:032x}.lock"))
}

fn fnv1a_128(bytes: &[u8]) -> u128 {
    let mut hash: u128 = 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d;
    for &byte in bytes {
        hash ^= u128::from(byte);
        hash = hash.wrapping_mul(0x0000_0000_0100_0000_0000_0000_0000_013b);
    }
    hash
}

#[cfg(test)]
mod tests;
