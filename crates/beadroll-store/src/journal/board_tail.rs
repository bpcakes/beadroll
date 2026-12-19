use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, Read as _, Seek as _, SeekFrom, Write as _};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use beadroll_core::json::{self, Value};
use beadroll_git::IoError;
use rustix::fs::{Mode, OFlags};

pub use beadroll_core::board::BOARD_MAX_EVENT_BYTES;

use super::paths;
use crate::error::Error;
use crate::failpoint::Failpoints;
use crate::fs::{entry_type, flush_atomic, flush_parent, rename_atomic, short_sha256_hex16};
use crate::settings::Clock;

const SCAN_CHUNK: usize = 65_536;
pub(crate) const MAX_TORN_SUFFIX_TRIES: u32 = 1024;

static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BoardTail {
    Whole,
    CompleteMissingNewline,
    Torn { valid_prefix_len: usize },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TrailingNewline {
    Keep,
    Append,
}

struct TempFile {
    path: PathBuf,
    active: bool,
}

impl TempFile {
    fn defuse(&mut self) {
        self.active = false;
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        if self.active {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

fn is_valid_board_tail_line(tail: &[u8]) -> bool {
    // Enforce the 262,144-byte max encoded line limit (including LF) before json::parse.
    if tail.len().saturating_add(1) > BOARD_MAX_EVENT_BYTES {
        return false;
    }
    if std::str::from_utf8(tail).is_err() {
        return false;
    }
    matches!(
        json::parse_strict(tail),
        Ok(parsed) if matches!(parsed.value, Value::Object(_))
    )
}

pub fn classify_board_tail(data: &[u8]) -> BoardTail {
    if data.is_empty() || data.ends_with(b"\n") {
        return BoardTail::Whole;
    }
    let cut = data
        .iter()
        .rposition(|b| *b == b'\n')
        .map_or(0, |at| at + 1);
    if is_valid_board_tail_line(&data[cut..]) {
        BoardTail::CompleteMissingNewline
    } else {
        BoardTail::Torn {
            valid_prefix_len: cut,
        }
    }
}

pub fn complete_board_prefix(data: &[u8]) -> Vec<u8> {
    match classify_board_tail(data) {
        BoardTail::Whole => data.to_vec(),
        BoardTail::CompleteMissingNewline => {
            let mut out = Vec::with_capacity(data.len() + 1);
            out.extend_from_slice(data);
            out.push(b'\n');
            out
        }
        BoardTail::Torn { valid_prefix_len } => data[..valid_prefix_len].to_vec(),
    }
}

fn create_private_temp(parent: &Path, stem: &OsStr) -> Result<(File, TempFile), Error> {
    let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC | OFlags::NOFOLLOW;
    let stem_bytes = stem.as_bytes();
    let prefix = if stem_bytes.len() <= 192 {
        format!(".{}", stem.to_string_lossy())
    } else {
        format!(".tmp-{}", short_sha256_hex16(stem_bytes))
    };
    let pid = std::process::id();
    for attempt in 0..64 {
        let path = if attempt == 0 {
            parent.join(format!("{prefix}.{pid}.tmp"))
        } else {
            let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
            parent.join(format!("{prefix}.{pid}-{seq}.tmp"))
        };
        match rustix::fs::open(&path, flags, Mode::RUSR | Mode::WUSR) {
            Ok(fd) => {
                let file = File::from(fd);
                let guard = TempFile { path, active: true };
                let meta = file.metadata().map_err(|e| IoError::at(&e, &guard.path))?;
                if (meta.mode() & 0o777) != 0o600 {
                    rustix::fs::fchmod(&file, Mode::RUSR | Mode::WUSR)
                        .map_err(|e| IoError::at(&io::Error::from(e), &guard.path))?;
                }
                return Ok((file, guard));
            }
            Err(rustix::io::Errno::EXIST) => continue,
            Err(error) => return Err(IoError::at(&io::Error::from(error), &path).into()),
        }
    }
    Err(Error::io_message(format!(
        "could not allocate a temporary file in {}",
        parent.display()
    )))
}

fn copy_exact_range(
    src: &mut File,
    src_path: &Path,
    offset: u64,
    len: u64,
    dst: &mut File,
    dst_path: &Path,
) -> Result<(), Error> {
    src.seek(SeekFrom::Start(offset))
        .map_err(|e| IoError::at(&e, src_path))?;
    let mut remaining = len;
    let mut buf = vec![0u8; SCAN_CHUNK];
    while remaining > 0 {
        let want = remaining.min(buf.len() as u64) as usize;
        let read = src
            .read(&mut buf[..want])
            .map_err(|e| IoError::at(&e, src_path))?;
        if read == 0 {
            return Err(
                IoError::at(&io::Error::from(io::ErrorKind::UnexpectedEof), src_path).into(),
            );
        }
        dst.write_all(&buf[..read])
            .map_err(|e| IoError::at(&e, dst_path))?;
        remaining -= read as u64;
    }
    Ok(())
}

fn torn_base_name(name_text: &str, stamp: i128) -> String {
    // Leave 12 bytes headroom for `-{u32}` disambiguation within POSIX NAME_MAX (255).
    const MAX_TORN_BASE_BYTES: usize = 255 - 12;
    let preferred = format!("{name_text}.torn-{stamp}");
    if preferred.len() <= MAX_TORN_BASE_BYTES {
        return preferred;
    }
    format!(
        "seg-{}.torn-{stamp}",
        short_sha256_hex16(name_text.as_bytes())
    )
}

fn torn_candidate_path(src_path: &Path, name_text: &str, stamp: i128, suffix: u32) -> PathBuf {
    let base = torn_base_name(name_text, stamp);
    if suffix == 0 {
        src_path.with_file_name(base)
    } else {
        src_path.with_file_name(format!("{base}-{suffix}"))
    }
}

fn parent_or_dot(path: &Path) -> &Path {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

fn write_torn_exclusive(
    src: &mut File,
    src_path: &Path,
    offset: u64,
    len: u64,
    stamp: i128,
    failpoints: &Failpoints,
) -> Result<PathBuf, Error> {
    let parent = parent_or_dot(src_path);
    let name = src_path.file_name().unwrap_or_default();
    let name_text = name.to_string_lossy();
    let mut start_suffix = None;
    for suffix in 0..MAX_TORN_SUFFIX_TRIES {
        let candidate = torn_candidate_path(src_path, &name_text, stamp, suffix);
        if entry_type(&candidate)?.is_none() {
            start_suffix = Some(suffix);
            break;
        }
    }
    let start_suffix = start_suffix.ok_or_else(|| {
        Error::io_message(format!(
            "too many torn quarantine files for {}",
            src_path.display()
        ))
    })?;
    let target_hint = torn_candidate_path(src_path, &name_text, stamp, start_suffix);
    let torn_stem = target_hint.file_name().unwrap_or(name);
    let (mut dst, tmp) = create_private_temp(parent, torn_stem)?;
    copy_exact_range(src, src_path, offset, len, &mut dst, &tmp.path)?;
    flush_atomic(&dst, &target_hint, failpoints)?;
    drop(dst);
    for suffix in start_suffix..MAX_TORN_SUFFIX_TRIES {
        let candidate = torn_candidate_path(src_path, &name_text, stamp, suffix);
        match std::fs::hard_link(&tmp.path, &candidate) {
            Ok(()) => {
                drop(tmp);
                flush_parent(&candidate, failpoints)?;
                return Ok(candidate);
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(IoError::at(&error, &candidate).into()),
        }
    }
    Err(Error::io_message(format!(
        "too many torn quarantine files for {}",
        src_path.display()
    )))
}

fn rewrite_segment_prefix(
    src: &mut File,
    path: &Path,
    prefix_len: u64,
    newline: TrailingNewline,
    failpoints: &Failpoints,
) -> Result<(), Error> {
    let parent = parent_or_dot(path);
    let name = path.file_name().unwrap_or_default();
    let (mut dst, mut tmp) = create_private_temp(parent, name)?;
    copy_exact_range(src, path, 0, prefix_len, &mut dst, &tmp.path)?;
    if newline == TrailingNewline::Append {
        dst.write_all(b"\n")
            .map_err(|e| IoError::at(&e, &tmp.path))?;
    }
    flush_atomic(&dst, path, failpoints)?;
    drop(dst);
    rename_atomic(path, failpoints, || std::fs::rename(&tmp.path, path))?;
    tmp.defuse();
    flush_parent(path, failpoints)?;
    Ok(())
}

fn cut_as_usize(cut: u64, path: &Path) -> Result<usize, Error> {
    usize::try_from(cut).map_err(|_| {
        Error::io_message(format!(
            "board journal segment exceeds addressable size: {}",
            path.display()
        ))
    })
}

fn find_tail_cut(file: &mut File, path: &Path, len: u64) -> Result<BoardTail, Error> {
    let window_start = len.saturating_sub(BOARD_MAX_EVENT_BYTES as u64);
    let window_len = (len - window_start) as usize;
    let mut tail_buf = vec![0u8; window_len];
    file.seek(SeekFrom::Start(window_start))
        .and_then(|_| file.read_exact(&mut tail_buf))
        .map_err(|e| IoError::at(&e, path))?;
    if let Some(rel) = tail_buf.iter().rposition(|b| *b == b'\n') {
        let cut = window_start + rel as u64 + 1;
        return if is_valid_board_tail_line(&tail_buf[rel + 1..]) {
            Ok(BoardTail::CompleteMissingNewline)
        } else {
            Ok(BoardTail::Torn {
                valid_prefix_len: cut_as_usize(cut, path)?,
            })
        };
    }
    if window_start == 0 {
        return if is_valid_board_tail_line(&tail_buf) {
            Ok(BoardTail::CompleteMissingNewline)
        } else {
            Ok(BoardTail::Torn {
                valid_prefix_len: 0,
            })
        };
    }
    // No newline in the final 262,144 bytes: the tail is oversized; scan backward in bounded chunks.
    let mut pos = window_start;
    let mut chunk = vec![0u8; SCAN_CHUNK];
    while pos > 0 {
        let start = pos.saturating_sub(SCAN_CHUNK as u64);
        let chunk_len = (pos - start) as usize;
        file.seek(SeekFrom::Start(start))
            .and_then(|_| file.read_exact(&mut chunk[..chunk_len]))
            .map_err(|e| IoError::at(&e, path))?;
        if let Some(rel) = chunk[..chunk_len].iter().rposition(|b| *b == b'\n') {
            let cut = start + rel as u64 + 1;
            return Ok(BoardTail::Torn {
                valid_prefix_len: cut_as_usize(cut, path)?,
            });
        }
        pos = start;
    }
    Ok(BoardTail::Torn {
        valid_prefix_len: 0,
    })
}

/// Repair an unterminated or torn board journal segment tail in place.
/// Callers must hold the board workspace lock so no concurrent append races the rewrite.
pub fn repair_board_tail(
    path: &Path,
    clock: &Clock,
    failpoints: &Failpoints,
) -> Result<BoardTail, Error> {
    repair_board_tail_at(path, clock.real_ns(), failpoints)
}

fn repair_board_tail_at(
    path: &Path,
    stamp_ns: i128,
    failpoints: &Failpoints,
) -> Result<BoardTail, Error> {
    paths::reject_symlink_segment(path)?;
    let mut file = rustix::fs::open(
        path,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
        Mode::empty(),
    )
    .map(File::from)
    .map_err(|error| IoError::at(&io::Error::from(error), path))?;
    let meta = file.metadata().map_err(|e| IoError::at(&e, path))?;
    if !meta.file_type().is_file() {
        return Err(IoError::at(
            &io::Error::new(
                io::ErrorKind::InvalidInput,
                "board journal segment is not a regular file",
            ),
            path,
        )
        .into());
    }
    let len = meta.len();
    if len == 0 {
        return Ok(BoardTail::Whole);
    }
    let mut last = [0u8];
    file.seek(SeekFrom::Start(len - 1))
        .and_then(|_| file.read_exact(&mut last))
        .map_err(|e| IoError::at(&e, path))?;
    if last == *b"\n" {
        return Ok(BoardTail::Whole);
    }
    let classification = find_tail_cut(&mut file, path, len)?;
    match classification {
        BoardTail::Whole => Ok(BoardTail::Whole),
        BoardTail::CompleteMissingNewline => {
            rewrite_segment_prefix(&mut file, path, len, TrailingNewline::Append, failpoints)?;
            Ok(BoardTail::CompleteMissingNewline)
        }
        BoardTail::Torn { valid_prefix_len } => {
            let cut = valid_prefix_len as u64;
            write_torn_exclusive(&mut file, path, cut, len - cut, stamp_ns, failpoints)?;
            rewrite_segment_prefix(&mut file, path, cut, TrailingNewline::Keep, failpoints)?;
            Ok(BoardTail::Torn { valid_prefix_len })
        }
    }
}

#[cfg(test)]
mod tests;
