use std::fs::File;
use std::io::{self, Read as _, Seek as _, SeekFrom};
use std::path::Path;

use beadroll_core::json;
use beadroll_git::IoError;
use rustix::fs::{Mode, OFlags};

use super::paths;
use crate::error::Error;
use crate::failpoint::Failpoints;
use crate::fs::{FileMode, write_atomic};
use crate::settings::Clock;

pub const BOARD_MAX_EVENT_BYTES: usize = 262_144;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BoardTail {
    Whole,
    CompleteMissingNewline,
    Torn { valid_prefix_len: usize },
}

pub fn classify_board_tail(data: &[u8]) -> BoardTail {
    if data.is_empty() || data.ends_with(b"\n") {
        return BoardTail::Whole;
    }
    let cut = data
        .iter()
        .rposition(|b| *b == b'\n')
        .map_or(0, |at| at + 1);
    let tail = &data[cut..];
    // Enforce the 262,144-byte max encoded line limit (including LF) before json::parse.
    if tail.len().saturating_add(1) > BOARD_MAX_EVENT_BYTES {
        return BoardTail::Torn {
            valid_prefix_len: cut,
        };
    }
    if std::str::from_utf8(tail).is_ok() && json::parse(tail).is_ok() {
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

pub fn repair_board_tail(
    path: &Path,
    clock: &Clock,
    failpoints: &Failpoints,
) -> Result<BoardTail, Error> {
    paths::reject_symlink_segment(path)?;
    let mut file = rustix::fs::open(
        path,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
        Mode::empty(),
    )
    .map(File::from)
    .map_err(|error| IoError::at(&io::Error::from(error), path))?;
    let meta = file.metadata().map_err(|e| IoError::at(&e, path))?;
    if meta.is_file() {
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
        file.seek(SeekFrom::Start(0))
            .map_err(|e| IoError::at(&e, path))?;
    }
    let mut data = Vec::new();
    file.read_to_end(&mut data)
        .map_err(|e| IoError::at(&e, path))?;
    let classification = classify_board_tail(&data);
    match classification {
        BoardTail::Whole => Ok(BoardTail::Whole),
        BoardTail::CompleteMissingNewline => {
            let mut fixed = data;
            fixed.push(b'\n');
            write_atomic(path, &fixed, FileMode::Private, failpoints)?;
            Ok(BoardTail::CompleteMissingNewline)
        }
        BoardTail::Torn { valid_prefix_len } => {
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            let torn = path.with_file_name(format!("{name}.torn-{}", clock.real_ns()));
            write_atomic(
                &torn,
                &data[valid_prefix_len..],
                FileMode::Private,
                failpoints,
            )?;
            write_atomic(
                path,
                &data[..valid_prefix_len],
                FileMode::Private,
                failpoints,
            )?;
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
    fn board_tail_enforces_exact_262144_byte_bound_including_newline() {
        assert_eq!(classify_board_tail(b""), BoardTail::Whole);
        assert_eq!(classify_board_tail(b"{}\n"), BoardTail::Whole);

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
    fn repair_board_tail_quarantines_oversized_and_truncated_tails_and_rejects_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let clock = Clock::system();
        let failpoints = Failpoints::default();

        let seg = dir.path().join("000001.jsonl");
        let mut content = b"{\"v\":2}\n".to_vec();
        let oversized = json_object_of_len(BOARD_MAX_EVENT_BYTES);
        content.extend_from_slice(&oversized);
        std::fs::write(&seg, &content).unwrap();

        let outcome = repair_board_tail(&seg, &clock, &failpoints).unwrap();
        assert_eq!(
            outcome,
            BoardTail::Torn {
                valid_prefix_len: 8
            }
        );
        assert_eq!(std::fs::read(&seg).unwrap(), b"{\"v\":2}\n");
        let torn_files: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.path())
            .filter(|p| p.file_name().unwrap().to_string_lossy().contains(".torn-"))
            .collect();
        assert_eq!(torn_files.len(), 1);
        assert_eq!(std::fs::read(&torn_files[0]).unwrap(), oversized);

        // Complete JSON missing trailing LF within the bound gets terminated cleanly.
        let unended = dir.path().join("000002.jsonl");
        std::fs::write(&unended, b"{\"v\":2}").unwrap();
        assert_eq!(
            repair_board_tail(&unended, &clock, &failpoints).unwrap(),
            BoardTail::CompleteMissingNewline
        );
        assert_eq!(std::fs::read(&unended).unwrap(), b"{\"v\":2}\n");

        // Symlink segment is rejected.
        let link = dir.path().join("000003.jsonl");
        std::os::unix::fs::symlink(&unended, &link).unwrap();
        assert!(repair_board_tail(&link, &clock, &failpoints).is_err());
    }
}
