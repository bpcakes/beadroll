use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, Read as _, Seek as _, SeekFrom, Write as _};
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
use crate::fs::{flush_atomic, flush_parent, rename_atomic};
use crate::settings::Clock;

const SCAN_CHUNK: usize = 65_536;
const MAX_TORN_SUFFIX_TRIES: u32 = 1024;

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
    let stem_text = stem.to_string_lossy();
    let pid = std::process::id();
    for _ in 0..64 {
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = parent.join(format!(".{stem_text}.{pid}-{seq}.tmp"));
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
    let mut limited = (&mut *src).take(len);
    let copied = io::copy(&mut limited, dst).map_err(|e| IoError::at(&e, dst_path))?;
    if copied != len {
        return Err(IoError::at(&io::Error::from(io::ErrorKind::UnexpectedEof), src_path).into());
    }
    Ok(())
}

fn write_torn_exclusive(
    src: &mut File,
    src_path: &Path,
    offset: u64,
    len: u64,
    stamp: i128,
    failpoints: &Failpoints,
) -> Result<PathBuf, Error> {
    let parent = src_path.parent().unwrap_or_else(|| Path::new("."));
    let name = src_path.file_name().unwrap_or_default();
    let name_text = name.to_string_lossy();
    let (mut dst, tmp) = create_private_temp(parent, name)?;
    copy_exact_range(src, src_path, offset, len, &mut dst, &tmp.path)?;
    let torn_hint = src_path.with_file_name(format!("{name_text}.torn-{stamp}"));
    flush_atomic(&dst, &torn_hint, failpoints)?;
    drop(dst);
    for suffix in 0..MAX_TORN_SUFFIX_TRIES {
        let candidate = if suffix == 0 {
            src_path.with_file_name(format!("{name_text}.torn-{stamp}"))
        } else {
            src_path.with_file_name(format!("{name_text}.torn-{stamp}-{suffix}"))
        };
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
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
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
mod tests {
    use super::*;

    fn json_object_of_len(total_without_lf: usize) -> Vec<u8> {
        let prefix = b"{\"k\":\"";
        let suffix = b"\"}";
        let pad = total_without_lf - prefix.len() - suffix.len();
        let mut out = Vec::with_capacity(total_without_lf);
        out.extend_from_slice(prefix);
        out.resize(prefix.len() + pad, b'a');
        out.extend_from_slice(suffix);
        assert_eq!(out.len(), total_without_lf);
        out
    }

    #[test]
    fn board_tail_enforces_exact_262144_byte_bound_and_requires_json_object() {
        assert_eq!(classify_board_tail(b""), BoardTail::Whole);
        assert_eq!(classify_board_tail(b"{}\n"), BoardTail::Whole);

        for non_object in [
            b"123".as_slice(),
            b"null",
            b"[]",
            b"\"hello\"",
            b"true",
            b"{\"v\":2,\"v\":2}",
            b"\xff\xfe",
        ] {
            assert_eq!(
                classify_board_tail(non_object),
                BoardTail::Torn {
                    valid_prefix_len: 0
                }
            );
            assert!(complete_board_prefix(non_object).is_empty());
        }

        let exact_fit = json_object_of_len(BOARD_MAX_EVENT_BYTES - 1);
        assert_eq!(
            classify_board_tail(&exact_fit),
            BoardTail::CompleteMissingNewline
        );
        let mut expected = exact_fit.clone();
        expected.push(b'\n');
        assert_eq!(complete_board_prefix(&exact_fit), expected);

        let one_too_long = json_object_of_len(BOARD_MAX_EVENT_BYTES);
        assert_eq!(
            classify_board_tail(&one_too_long),
            BoardTail::Torn {
                valid_prefix_len: 0
            }
        );
        assert!(complete_board_prefix(&one_too_long).is_empty());

        let mut with_prefix = b"{\"v\":2}\n".to_vec();
        let cut = with_prefix.len();
        with_prefix.extend_from_slice(&one_too_long);
        assert_eq!(
            classify_board_tail(&with_prefix),
            BoardTail::Torn {
                valid_prefix_len: cut
            }
        );
        assert_eq!(complete_board_prefix(&with_prefix), b"{\"v\":2}\n");
    }

    #[test]
    fn repair_board_tail_streams_oversized_preserves_torn_collisions_and_rejects_non_regular() {
        let dir = tempfile::tempdir().unwrap();
        let clock = Clock::system();
        let failpoints = Failpoints::default();

        // Multi-chunk oversized tail (> 262,144 bytes) streams cleanly and preserves prefix.
        let seg = dir.path().join("000001.jsonl");
        let mut content = b"{\"v\":2}\n".to_vec();
        let oversized = vec![b'x'; BOARD_MAX_EVENT_BYTES + SCAN_CHUNK * 3 + 17];
        content.extend_from_slice(&oversized);
        std::fs::write(&seg, &content).unwrap();

        let stamp = 1_700_000_000i128;
        assert_eq!(
            repair_board_tail_at(&seg, stamp, &failpoints).unwrap(),
            BoardTail::Torn {
                valid_prefix_len: 8
            }
        );
        assert_eq!(std::fs::read(&seg).unwrap(), b"{\"v\":2}\n");
        let first_torn = dir.path().join(format!("000001.jsonl.torn-{stamp}"));
        assert_eq!(std::fs::read(&first_torn).unwrap(), oversized);

        // Second repair at identical timestamp writes -1 instead of overwriting the first.
        let mut second = b"{\"v\":2}\n".to_vec();
        second.extend_from_slice(b"123");
        std::fs::write(&seg, &second).unwrap();
        assert_eq!(
            repair_board_tail_at(&seg, stamp, &failpoints).unwrap(),
            BoardTail::Torn {
                valid_prefix_len: 8
            }
        );
        assert_eq!(std::fs::read(&first_torn).unwrap(), oversized);
        let second_torn = dir.path().join(format!("000001.jsonl.torn-{stamp}-1"));
        assert_eq!(std::fs::read(&second_torn).unwrap(), b"123");
        assert_eq!(std::fs::read(&seg).unwrap(), b"{\"v\":2}\n");

        // Complete JSON object missing trailing LF within the bound gets terminated cleanly.
        let unended = dir.path().join("000002.jsonl");
        std::fs::write(&unended, b"{\"v\":2}").unwrap();
        assert_eq!(
            repair_board_tail(&unended, &clock, &failpoints).unwrap(),
            BoardTail::CompleteMissingNewline
        );
        assert_eq!(std::fs::read(&unended).unwrap(), b"{\"v\":2}\n");

        // Symlink, directory, and FIFO segments are all rejected without blocking.
        let link = dir.path().join("000003.jsonl");
        std::os::unix::fs::symlink(&unended, &link).unwrap();
        assert!(repair_board_tail(&link, &clock, &failpoints).is_err());

        let subdir = dir.path().join("000004.jsonl");
        std::fs::create_dir(&subdir).unwrap();
        assert!(repair_board_tail(&subdir, &clock, &failpoints).is_err());

        let fifo = dir.path().join("000005.jsonl");
        assert!(
            std::process::Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .unwrap()
                .success()
        );
        assert!(repair_board_tail(&fifo, &clock, &failpoints).is_err());
    }
}
