use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, Write as _};
use std::os::fd::AsFd;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use beadroll_git::IoError;
use rustix::fs::{AtFlags, Mode, OFlags};

use super::directory::parent_of;
use super::{Durability, flush_atomic, rename_atomic, short_sha256_hex16};
use crate::Error;
use crate::failpoint::Failpoints;

pub(crate) const MAX_TEMP_STEM_BYTES: usize = 192;
static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum TempName {
    PidFirst,
    Sequenced,
}

pub(crate) fn path_for(target: &Path, sequence: Option<u64>) -> PathBuf {
    let name = target.file_name().unwrap_or_default().as_bytes();
    let mut raw = Vec::with_capacity(name.len().min(MAX_TEMP_STEM_BYTES) + 32);
    raw.push(b'.');
    if name.len() <= MAX_TEMP_STEM_BYTES {
        raw.extend_from_slice(name);
    } else {
        raw.extend_from_slice(format!("tmp-{}", short_sha256_hex16(name)).as_bytes());
    }
    let pid = std::process::id();
    match sequence {
        None => raw.extend_from_slice(format!(".{pid}.tmp").as_bytes()),
        Some(seq) => raw.extend_from_slice(format!(".{pid}-{seq}.tmp").as_bytes()),
    }
    target.with_file_name(OsStr::from_bytes(&raw))
}

#[derive(Debug)]
#[must_use = "dropping a temporary file unlinks it until rename succeeds"]
pub(crate) struct TempFile<D: AsFd> {
    pub(crate) dir: D,
    pub(crate) path: PathBuf,
    active: bool,
}

impl<D: AsFd> TempFile<D> {
    pub(crate) fn track(dir: D, path: PathBuf) -> Self {
        Self {
            dir,
            path,
            active: true,
        }
    }

    pub(crate) fn create_private(
        dir: D,
        target: &Path,
        display: &Path,
        naming: TempName,
    ) -> Result<(File, Self), Error> {
        let flags =
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        for attempt in 0..64 {
            let seq = (attempt > 0 || naming == TempName::Sequenced)
                .then(|| TEMP_SEQ.fetch_add(1, Ordering::Relaxed));
            let path = path_for(target, seq);
            let fd = match rustix::fs::openat(&dir, &path, flags, Mode::RUSR | Mode::WUSR) {
                Ok(fd) => fd,
                Err(rustix::io::Errno::EXIST) => continue,
                Err(err) => {
                    let tmp = display.with_file_name(path.file_name().unwrap_or_default());
                    return Err(IoError::at(&io::Error::from(err), tmp).into());
                }
            };
            let guard = Self::track(dir, path);
            let file = File::from(fd);
            let context = match naming {
                TempName::PidFirst => &guard.path,
                TempName::Sequenced => display,
            };
            let meta = file.metadata().map_err(|err| IoError::at(&err, context))?;
            if (meta.mode() & 0o777) != 0o600 {
                rustix::fs::fchmod(&file, Mode::RUSR | Mode::WUSR)
                    .map_err(|err| IoError::at(&io::Error::from(err), context))?;
            }
            return Ok((file, guard));
        }
        let dir = parent_of(display).display();
        Err(Error::io_message(match naming {
            TempName::PidFirst => format!("could not allocate a temporary file in {dir}"),
            TempName::Sequenced => format!("could not allocate temporary file in {dir}"),
        }))
    }

    pub(crate) fn rename(&mut self, target: &Path) -> io::Result<()> {
        rustix::fs::renameat(&self.dir, &self.path, &self.dir, target)?;
        self.active = false;
        Ok(())
    }

    pub(crate) fn install(
        &mut self,
        target: &Path,
        display: &Path,
        failpoints: &Failpoints,
    ) -> Result<(), IoError> {
        rename_atomic(display, failpoints, || self.rename(target))
    }
}

impl<D: AsFd> Drop for TempFile<D> {
    fn drop(&mut self) {
        if self.active {
            let _ = rustix::fs::unlinkat(&self.dir, &self.path, AtFlags::empty());
        }
    }
}

pub(crate) fn write_parts(
    mut file: &File,
    path: &Path,
    parts: &[&[u8]],
    durability: Durability,
    failpoints: &Failpoints,
) -> Result<(), Error> {
    for part in parts {
        file.write_all(part)
            .map_err(|err| IoError::at(&err, path))?;
    }
    if durability != Durability::Cache {
        flush_atomic(file, path, failpoints)?;
    }
    Ok(())
}
