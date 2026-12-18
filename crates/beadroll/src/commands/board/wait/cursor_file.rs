use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, Read as _};
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use beadroll_core::board::{BoardCaller, BoardProjection};
use beadroll_core::code::Code;
use beadroll_git::{Cancel, Deadline, IoError, realpath};
use beadroll_store::{Failpoints, FileMode, LockCreate, LockedFile, Settings, write_atomic};
use rustix::fs::{Mode, OFlags};

use super::cursor_codec::{
    BoardWatchState, MAX_WAIT_CURSOR_BYTES, WAIT_CURSOR_VERSION, WaitCursorFile, WaitFilter,
    decode_wait_cursor_file, encode_wait_cursor_file,
};
use super::detect::{WatchAdvance, apply_watch_advance};
use crate::commands::Failure;

const CURSOR_LOCK_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Debug)]
pub(super) struct CursorFileHandle {
    path: PathBuf,
    lock_path: PathBuf,
    canonical_home: PathBuf,
}

#[derive(Clone)]
pub(super) struct BoardAdvanceCommit {
    pub(super) seed_state: BoardWatchState,
    pub(super) projection: Arc<BoardProjection>,
    pub(super) caller: BoardCaller,
    pub(super) advances: Vec<WatchAdvance>,
}

impl CursorFileHandle {
    pub(super) fn resolve(
        raw_path: &Path,
        caller_cwd: &Path,
        detached: &Settings,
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
        if canonical.file_name().is_none() {
            return Err(Failure::new(
                Code::Validation,
                "--cursor-file must name a file path",
            ));
        }

        let bead_home = detached.home()?;
        let canonical_home = realpath(bead_home.as_os_str(), Path::new("/"));
        reject_inside_home(&canonical, &canonical_home, "--cursor-file")?;

        let parent_meta =
            std::fs::metadata(parent).map_err(|err| Failure::from(IoError::at(&err, parent)))?;
        if !parent_meta.is_dir() {
            return Err(Failure::new(
                Code::Validation,
                format!(
                    "--cursor-file parent is not a directory: {}",
                    parent.display()
                ),
            ));
        }

        match std::fs::symlink_metadata(&canonical) {
            Ok(meta) if !meta.file_type().is_file() => {
                return Err(Failure::new(
                    Code::Validation,
                    format!(
                        "--cursor-file must point to a regular file: {}",
                        canonical.display()
                    ),
                ));
            }
            Ok(_) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(IoError::at(&err, &canonical).into()),
        }

        let lock_path = sibling_lock_path(&canonical)?;
        let canonical_lock = realpath(lock_path.as_os_str(), Path::new("/"));
        reject_inside_home(&canonical_lock, &canonical_home, "--cursor-file lock")?;

        Ok(Self {
            path: canonical,
            lock_path,
            canonical_home,
        })
    }

    pub(super) fn load(
        &self,
        expected_caller: &str,
        expected_filter: &WaitFilter,
        deadline: Deadline,
        cancel: Option<&Cancel>,
    ) -> Result<Option<WaitCursorFile>, Failure> {
        let lock_deadline = Deadline::after(CURSOR_LOCK_TIMEOUT).min(deadline);
        let _guard =
            LockedFile::open_until(&self.lock_path, LockCreate::Create, lock_deadline, cancel)?;
        self.read_validated_locked(expected_caller, expected_filter)
    }

    pub(super) fn persist_advances(
        &self,
        expected_caller: &str,
        expected_filter: &WaitFilter,
        commits: &[BoardAdvanceCommit],
        now_ms: u64,
        failpoints: &Failpoints,
    ) -> Result<(), Failure> {
        if commits.is_empty() {
            return Ok(());
        }
        let current_real = realpath(self.path.as_os_str(), Path::new("/"));
        reject_inside_home(&current_real, &self.canonical_home, "--cursor-file")?;

        let _guard = LockedFile::open_until(
            &self.lock_path,
            LockCreate::Create,
            Deadline::after(CURSOR_LOCK_TIMEOUT),
            None,
        )?;
        let mut file = match self.read_validated_locked(expected_caller, expected_filter)? {
            Some(existing) => existing,
            None => WaitCursorFile {
                version: WAIT_CURSOR_VERSION,
                caller_binding: expected_caller.to_owned(),
                filter: expected_filter.clone(),
                boards: BTreeMap::new(),
            },
        };

        for commit in commits {
            match file.boards.entry(commit.seed_state.key.clone()) {
                std::collections::btree_map::Entry::Vacant(slot) => {
                    let mut entry = commit.seed_state.clone();
                    for advance in &commit.advances {
                        apply_watch_advance(
                            &mut entry,
                            &commit.projection,
                            &commit.caller,
                            advance,
                            now_ms,
                        );
                    }
                    slot.insert(entry);
                }
                std::collections::btree_map::Entry::Occupied(mut slot) => {
                    let entry = slot.get_mut();
                    if entry.caller_key != commit.caller.key() {
                        return Err(Failure::new(
                            Code::Validation,
                            format!(
                                "--cursor-file board entry caller {:?} does not match {:?}",
                                entry.caller_key,
                                commit.caller.key()
                            ),
                        ));
                    }
                    for (&tid, seed_thread) in &commit.seed_state.watched_threads {
                        entry
                            .watched_threads
                            .entry(tid)
                            .or_insert_with(|| seed_thread.clone());
                    }
                    for advance in &commit.advances {
                        apply_watch_advance(
                            entry,
                            &commit.projection,
                            &commit.caller,
                            advance,
                            now_ms,
                        );
                    }
                }
            }
        }

        let bytes = encode_wait_cursor_file(&file)?;
        write_atomic(&self.path, &bytes, FileMode::Private, failpoints)?;
        Ok(())
    }

    fn read_validated_locked(
        &self,
        expected_caller: &str,
        expected_filter: &WaitFilter,
    ) -> Result<Option<WaitCursorFile>, Failure> {
        let Some(bytes) = read_regular_file(&self.path)? else {
            return Ok(None);
        };
        let file = decode_wait_cursor_file(&bytes).map_err(|mut err| {
            err.message = format!("{}: {}", self.path.display(), err.message);
            err
        })?;
        if file.caller_binding != expected_caller {
            return Err(Failure::new(
                Code::Validation,
                format!(
                    "--cursor-file {} is bound to caller {:?}, not {:?}",
                    self.path.display(),
                    file.caller_binding,
                    expected_caller
                ),
            ));
        }
        if file.filter != *expected_filter {
            return Err(Failure::new(
                Code::Validation,
                format!(
                    "--cursor-file {} is bound to filter {:?}, not {:?}",
                    self.path.display(),
                    file.filter.mode_name(),
                    expected_filter.mode_name()
                ),
            ));
        }
        Ok(Some(file))
    }
}

fn reject_inside_home(path: &Path, canonical_home: &Path, label: &str) -> Result<(), Failure> {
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

fn sibling_lock_path(cursor_path: &Path) -> Result<PathBuf, Failure> {
    let Some(name) = cursor_path.file_name() else {
        return Err(Failure::new(
            Code::Validation,
            "--cursor-file must name a file path",
        ));
    };
    let name_bytes = name.as_bytes();
    if name_bytes.len() <= 200 {
        let mut raw = b".".to_vec();
        raw.extend_from_slice(name_bytes);
        raw.extend_from_slice(b".lock");
        return Ok(cursor_path.with_file_name(OsStr::from_bytes(&raw)));
    }
    let hash = fnv1a_128(name_bytes);
    Ok(cursor_path.with_file_name(format!(".bead-wait-{hash:032x}.lock")))
}

fn fnv1a_128(bytes: &[u8]) -> u128 {
    let mut hash: u128 = 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d;
    for &byte in bytes {
        hash ^= u128::from(byte);
        hash = hash.wrapping_mul(0x0000_0000_0100_0000_0000_0000_0000_013b);
    }
    hash
}

fn read_regular_file(path: &Path) -> Result<Option<Vec<u8>>, Failure> {
    let fd = match rustix::fs::open(
        path,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(rustix::io::Errno::NOENT) => return Ok(None),
        Err(err) => return Err(IoError::at(&io::Error::from(err), path).into()),
    };
    let file = File::from(fd);
    let meta = file
        .metadata()
        .map_err(|err| Failure::from(IoError::at(&err, path)))?;
    if !meta.file_type().is_file() {
        return Err(Failure::new(
            Code::Validation,
            format!("--cursor-file must be a regular file: {}", path.display()),
        ));
    }
    if meta.len() > MAX_WAIT_CURSOR_BYTES as u64 {
        return Err(Failure::new(
            Code::Config,
            format!(
                "{}: wait cursor file exceeds maximum size of {MAX_WAIT_CURSOR_BYTES} bytes",
                path.display()
            ),
        ));
    }
    let mut bytes = Vec::with_capacity(usize::try_from(meta.len()).unwrap_or(0));
    file.take(MAX_WAIT_CURSOR_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|err| Failure::from(IoError::at(&err, path)))?;
    if bytes.len() > MAX_WAIT_CURSOR_BYTES {
        return Err(Failure::new(
            Code::Config,
            format!(
                "{}: wait cursor file exceeds maximum size of {MAX_WAIT_CURSOR_BYTES} bytes",
                path.display()
            ),
        ));
    }
    Ok(Some(bytes))
}
