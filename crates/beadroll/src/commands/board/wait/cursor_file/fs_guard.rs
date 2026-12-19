use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{self, Read as _, Write as _};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use beadroll_core::board::watch::MAX_WAIT_CURSOR_BYTES;
use beadroll_core::code::Code;
use beadroll_git::{Cancel, Deadline, Env, IoError, realpath};
use beadroll_store::Failpoints;
use rustix::fs::{
    AtFlags, FileType, FlockOperation, Mode, OFlags, fchmod, flock, fstat, fsync, openat, renameat,
    statat, unlinkat,
};

use crate::commands::Failure;

static CURSOR_TMP_SEQ: AtomicU64 = AtomicU64::new(1);
const MAX_ANCESTOR_STEPS: usize = 256;
const LOCK_RETRY_MS: [u64; 6] = [2, 4, 8, 16, 32, 50];

#[derive(Debug)]
pub(super) struct PinnedCursorDir {
    dir_fd: OwnedFd,
    dir_path: PathBuf,
    file_name: OsString,
    lock_name: OsString,
    display_path: PathBuf,
    bead_home: PathBuf,
    canonical_home: PathBuf,
}

#[derive(Debug)]
pub(super) struct DirLockGuard {
    file: File,
}

impl Drop for DirLockGuard {
    fn drop(&mut self) {
        let _ = flock(&self.file, FlockOperation::Unlock);
    }
}

struct TmpCleanup<'a> {
    dir_fd: &'a OwnedFd,
    name: OsString,
    armed: bool,
}

impl Drop for TmpCleanup<'_> {
    fn drop(&mut self) {
        if self.armed {
            let _ = unlinkat(self.dir_fd, self.name.as_os_str(), AtFlags::empty());
        }
    }
}

impl PinnedCursorDir {
    pub(super) fn resolve(
        raw_path: &Path,
        caller_cwd: &Path,
        bead_home: PathBuf,
    ) -> Result<Self, Failure> {
        if !caller_cwd.is_absolute() {
            return Err(Failure::new(
                Code::Config,
                "caller working directory must be absolute to resolve --cursor-file",
            ));
        }
        let joined = if raw_path.is_absolute() {
            raw_path.to_path_buf()
        } else {
            caller_cwd.join(raw_path)
        };
        let canonical = realpath(joined.as_os_str(), Path::new("/"));
        let Some(parent) = canonical.parent() else {
            return Err(Failure::new(
                Code::Validation,
                "--cursor-file must name a file path",
            ));
        };
        let Some(file_name) = canonical.file_name().map(OsStr::to_os_string) else {
            return Err(Failure::new(
                Code::Validation,
                "--cursor-file must name a file path",
            ));
        };
        if file_name.as_bytes().is_empty()
            || file_name.as_bytes() == b"."
            || file_name.as_bytes() == b".."
            || file_name.as_bytes().contains(&b'/')
        {
            return Err(Failure::new(
                Code::Validation,
                "--cursor-file must name a regular file",
            ));
        }

        let canonical_home = realpath(bead_home.as_os_str(), Path::new("/"));
        reject_lexical_inside_home(&canonical, &canonical_home, "--cursor-file")?;

        let dir_fd = open_parent_dir(parent)?;
        reject_dir_inside_home(&dir_fd, &bead_home, &canonical_home, "--cursor-file")?;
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

    pub(super) fn display_path(&self) -> &Path {
        &self.display_path
    }

    pub(super) fn lock_sibling(
        &self,
        deadline: Deadline,
        cancel: Option<&Cancel>,
    ) -> Result<DirLockGuard, Failure> {
        let lock_path = self.dir_path.join(&self.lock_name);
        let mut attempt = 0usize;
        loop {
            check_limits(deadline, cancel)?;
            let flags = OFlags::RDWR | OFlags::NOFOLLOW | OFlags::CLOEXEC;
            let open = |flags| {
                openat(
                    &self.dir_fd,
                    self.lock_name.as_os_str(),
                    flags,
                    Mode::RUSR | Mode::WUSR,
                )
            };
            let fd = match open(flags | OFlags::CREATE) {
                // Concurrent creators on macOS can get ENOENT even when the other writer won.
                Err(rustix::io::Errno::NOENT) => open(flags),
                result => result,
            }
            .map_err(|err| Failure::from(IoError::at(&io::Error::from(err), &lock_path)))?;
            let file = File::from(fd);
            let meta = file
                .metadata()
                .map_err(|err| Failure::from(IoError::at(&err, &lock_path)))?;
            if !meta.file_type().is_file() {
                return Err(Failure::new(
                    Code::Validation,
                    format!(
                        "--cursor-file lock must be a regular file: {}",
                        lock_path.display()
                    ),
                ));
            }
            if (meta.mode() & 0o777) != 0o600 {
                let _ = fchmod(&file, Mode::RUSR | Mode::WUSR);
            }
            match flock(&file, FlockOperation::NonBlockingLockExclusive) {
                Ok(()) => {
                    let locked_stat = fstat(&file).map_err(|err| {
                        Failure::from(IoError::at(&io::Error::from(err), &lock_path))
                    })?;
                    let same_entry = statat(
                        &self.dir_fd,
                        self.lock_name.as_os_str(),
                        AtFlags::SYMLINK_NOFOLLOW,
                    )
                    .ok()
                    .is_some_and(|st| {
                        st.st_dev == locked_stat.st_dev
                            && st.st_ino == locked_stat.st_ino
                            && locked_stat.st_nlink > 0
                    });
                    if same_entry {
                        reject_dir_inside_home(
                            &self.dir_fd,
                            &self.bead_home,
                            &self.canonical_home,
                            "--cursor-file",
                        )?;
                        return Ok(DirLockGuard { file });
                    }
                    let _ = flock(&file, FlockOperation::Unlock);
                }
                Err(rustix::io::Errno::WOULDBLOCK | rustix::io::Errno::INTR) => {}
                Err(err) => {
                    return Err(IoError::at(&io::Error::from(err), &lock_path).into());
                }
            }
            let wait_ms = LOCK_RETRY_MS[attempt.min(LOCK_RETRY_MS.len() - 1)];
            attempt = attempt.saturating_add(1);
            sleep_step(Duration::from_millis(wait_ms), deadline, cancel)?;
        }
    }

    pub(super) fn read_locked(&self) -> Result<Option<Vec<u8>>, Failure> {
        let fd = match openat(
            &self.dir_fd,
            self.file_name.as_os_str(),
            OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
            Mode::empty(),
        ) {
            Ok(fd) => fd,
            Err(rustix::io::Errno::NOENT) => return Ok(None),
            Err(err) => {
                return Err(IoError::at(&io::Error::from(err), &self.display_path).into());
            }
        };
        let file = File::from(fd);
        let meta = file
            .metadata()
            .map_err(|err| Failure::from(IoError::at(&err, &self.display_path)))?;
        if !meta.file_type().is_file() {
            return Err(Failure::new(
                Code::Validation,
                format!(
                    "--cursor-file must be a regular file: {}",
                    self.display_path.display()
                ),
            ));
        }
        if meta.len() > MAX_WAIT_CURSOR_BYTES as u64 {
            return Err(Failure::new(
                Code::Config,
                format!(
                    "{}: wait cursor file exceeds maximum size of {MAX_WAIT_CURSOR_BYTES} bytes",
                    self.display_path.display()
                ),
            ));
        }
        let mut bytes = Vec::with_capacity(usize::try_from(meta.len()).unwrap_or(0));
        file.take(MAX_WAIT_CURSOR_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|err| Failure::from(IoError::at(&err, &self.display_path)))?;
        if bytes.len() > MAX_WAIT_CURSOR_BYTES {
            return Err(Failure::new(
                Code::Config,
                format!(
                    "{}: wait cursor file exceeds maximum size of {MAX_WAIT_CURSOR_BYTES} bytes",
                    self.display_path.display()
                ),
            ));
        }
        Ok(Some(bytes))
    }

    pub(super) fn write_atomic_locked(
        &self,
        bytes: &[u8],
        failpoints: &Failpoints,
        batch_limits: Option<&Env>,
    ) -> Result<(), Failure> {
        check_regular_or_absent(
            &self.dir_fd,
            &self.file_name,
            &self.display_path,
            "--cursor-file",
        )?;
        let (mut tmp_file, tmp_name) =
            create_exclusive_tmp(&self.dir_fd, &self.dir_path, &self.file_name)?;
        let mut cleanup = TmpCleanup {
            dir_fd: &self.dir_fd,
            name: tmp_name,
            armed: true,
        };
        let tmp_path = self.dir_path.join(&cleanup.name);
        let meta = tmp_file
            .metadata()
            .map_err(|err| Failure::from(IoError::at(&err, &tmp_path)))?;
        if (meta.mode() & 0o777) != 0o600 {
            fchmod(&tmp_file, Mode::RUSR | Mode::WUSR)
                .map_err(|err| Failure::from(IoError::at(&io::Error::from(err), &tmp_path)))?;
        }
        tmp_file
            .write_all(bytes)
            .map_err(|err| Failure::from(IoError::at(&err, &tmp_path)))?;
        tmp_file
            .sync_all()
            .map_err(|err| Failure::from(IoError::at(&err, &tmp_path)))?;
        drop(tmp_file);

        failpoints.hit("wait.cursor.before-rename");
        if let Some(limits) = batch_limits {
            limits.check().map_err(beadroll_store::Error::from)?;
        }
        renameat(
            &self.dir_fd,
            cleanup.name.as_os_str(),
            &self.dir_fd,
            self.file_name.as_os_str(),
        )
        .map_err(|err| Failure::from(IoError::at(&io::Error::from(err), &self.display_path)))?;
        cleanup.armed = false;
        failpoints.hit("wait.cursor.after-rename");
        fsync(&self.dir_fd)
            .map_err(|err| Failure::from(IoError::at(&io::Error::from(err), &self.dir_path)))?;
        Ok(())
    }
}

fn open_parent_dir(parent: &Path) -> Result<OwnedFd, Failure> {
    match rustix::fs::open(
        parent,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => Ok(fd),
        Err(rustix::io::Errno::NOTDIR) => Err(Failure::new(
            Code::Validation,
            format!(
                "--cursor-file parent is not a directory: {}",
                parent.display()
            ),
        )),
        Err(err) => Err(IoError::at(&io::Error::from(err), parent).into()),
    }
}

fn check_regular_or_absent(
    dir_fd: &OwnedFd,
    name: &OsStr,
    display: &Path,
    label: &str,
) -> Result<(), Failure> {
    match statat(dir_fd, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(st) if FileType::from_raw_mode(st.st_mode) == FileType::RegularFile => Ok(()),
        Ok(_) => Err(Failure::new(
            Code::Validation,
            format!(
                "{label} must point to a regular file: {}",
                display.display()
            ),
        )),
        Err(rustix::io::Errno::NOENT) => Ok(()),
        Err(err) => Err(IoError::at(&io::Error::from(err), display).into()),
    }
}

fn reject_lexical_inside_home(
    path: &Path,
    canonical_home: &Path,
    label: &str,
) -> Result<(), Failure> {
    if path == canonical_home || path.starts_with(canonical_home) {
        return Err(Failure::new(
            Code::Validation,
            format!(
                "{label} must point outside BEAD_HOME ({})",
                canonical_home.display()
            ),
        ));
    }
    Ok(())
}

fn reject_dir_inside_home(
    dir_fd: &OwnedFd,
    bead_home: &Path,
    canonical_home: &Path,
    label: &str,
) -> Result<(), Failure> {
    let Ok(home_meta) = std::fs::metadata(bead_home) else {
        return Ok(());
    };
    let home_id = (home_meta.dev(), home_meta.ino());
    let mut current = rustix::io::fcntl_dupfd_cloexec(dir_fd.as_fd(), 0)
        .map_err(|err| Failure::from(IoError::at(&io::Error::from(err), bead_home)))?;
    for _ in 0..MAX_ANCESTOR_STEPS {
        let st = fstat(&current)
            .map_err(|err| Failure::from(IoError::at(&io::Error::from(err), bead_home)))?;
        let cur_id = (st.st_dev as u64, st.st_ino as u64);
        if cur_id == home_id {
            return Err(Failure::new(
                Code::Validation,
                format!(
                    "{label} must point outside BEAD_HOME ({})",
                    canonical_home.display()
                ),
            ));
        }
        let parent = match openat(
            &current,
            "..",
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        ) {
            Ok(fd) => fd,
            Err(_) => break,
        };
        let parent_st = match fstat(&parent) {
            Ok(st) => st,
            Err(_) => break,
        };
        let parent_id = (parent_st.st_dev as u64, parent_st.st_ino as u64);
        if parent_id == cur_id {
            break;
        }
        current = parent;
    }
    Ok(())
}

fn create_exclusive_tmp(
    dir_fd: &OwnedFd,
    dir_path: &Path,
    file_name: &OsStr,
) -> Result<(File, OsString), Failure> {
    let pid = std::process::id();
    let name_bytes = file_name.as_bytes();
    let prefix = if name_bytes.len() <= 180 {
        let mut raw = b".".to_vec();
        raw.extend_from_slice(name_bytes);
        raw
    } else {
        let hash = fnv1a_128(name_bytes);
        format!(".bead-wait-{hash:032x}").into_bytes()
    };
    let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    for _ in 0..64 {
        let seq = CURSOR_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let mut candidate = prefix.clone();
        candidate.extend_from_slice(format!(".{pid}-{seq}.tmp").as_bytes());
        let os_name = OsString::from(OsStr::from_bytes(&candidate));
        match openat(dir_fd, os_name.as_os_str(), flags, Mode::RUSR | Mode::WUSR) {
            Ok(fd) => return Ok((File::from(fd), os_name)),
            Err(rustix::io::Errno::EXIST) => continue,
            Err(err) => {
                return Err(IoError::at(&io::Error::from(err), dir_path.join(&os_name)).into());
            }
        }
    }
    Err(Failure::new(
        Code::Io,
        format!(
            "could not allocate exclusive temporary cursor file in {}",
            dir_path.display()
        ),
    ))
}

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

fn check_limits(deadline: Deadline, cancel: Option<&Cancel>) -> Result<(), Failure> {
    if let Some(cancel) = cancel {
        cancel.check().map_err(beadroll_store::Error::from)?;
    }
    if deadline.expired() {
        return Err(Failure::from(beadroll_store::Error::Timeout));
    }
    Ok(())
}

fn sleep_step(step: Duration, deadline: Deadline, cancel: Option<&Cancel>) -> Result<(), Failure> {
    check_limits(deadline, cancel)?;
    let target = Deadline::after(step).min(deadline);
    if let Some(cancel) = cancel {
        cancel
            .sleep_until(target)
            .map_err(beadroll_store::Error::from)?;
    } else if let Some(rem) = target.remaining()
        && !rem.is_zero()
    {
        std::thread::sleep(rem);
    }
    check_limits(deadline, cancel)
}
