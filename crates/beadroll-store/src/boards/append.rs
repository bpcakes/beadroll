use std::fs::File;
use std::io::{self, Seek as _, SeekFrom, Write as _};
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

use beadroll_core::board::BOARD_MAX_EVENT_BYTES;
use beadroll_git::IoError;
use rustix::fs::{Mode, OFlags};

use super::BoardWsLock;
use crate::error::Error;
use crate::failpoint::{Fired, kill_self};
use crate::fs::{flush_parent, flush_up_to, fsync, private_dirs};
use crate::journal::{active_segment_in, paths, repair_board_tail};

fn validate_encoded_lines(encoded_lines: &[Vec<u8>]) -> Result<usize, Error> {
    let mut total = 0usize;
    for line in encoded_lines {
        if line.is_empty() || !line.ends_with(b"\n") {
            return Err(Error::Validation(
                "board event line must be non-empty and end with LF".to_owned(),
            ));
        }
        if line.len() > BOARD_MAX_EVENT_BYTES {
            return Err(Error::Validation(format!(
                "encoded board event line is {} bytes, maximum is {BOARD_MAX_EVENT_BYTES}",
                line.len()
            )));
        }
        if line[..line.len() - 1].contains(&b'\n') {
            return Err(Error::Validation(
                "board event line must not contain embedded newlines".to_owned(),
            ));
        }
        total = total.saturating_add(line.len());
    }
    Ok(total)
}

fn open_board_segment_append(path: &Path) -> Result<File, Error> {
    let fd = rustix::fs::open(
        path,
        OFlags::WRONLY
            | OFlags::APPEND
            | OFlags::CREATE
            | OFlags::CLOEXEC
            | OFlags::NOFOLLOW
            | OFlags::NONBLOCK,
        Mode::RUSR | Mode::WUSR,
    )
    .map_err(|err| IoError::at(&io::Error::from(err), path))?;
    let file = File::from(fd);
    let meta = file.metadata().map_err(|err| IoError::at(&err, path))?;
    if !meta.file_type().is_file() {
        return Err(IoError::at(
            &io::Error::new(
                io::ErrorKind::InvalidInput,
                "board segment path is not a regular file",
            ),
            path,
        )
        .into());
    }
    if (meta.mode() & 0o777) != 0o600 {
        rustix::fs::fchmod(&file, Mode::RUSR | Mode::WUSR)
            .map_err(|err| IoError::at(&io::Error::from(err), path))?;
    }
    Ok(file)
}

/// Append pre-validated Format 2 JSONL event lines to the board store's active own-replica
/// segment while holding `ws.lock`, repairing existing segment tails via the bounded classifier.
pub fn append_board_events_locked(
    ws_lock: &BoardWsLock<'_>,
    encoded_lines: &[Vec<u8>],
) -> Result<PathBuf, Error> {
    let total = validate_encoded_lines(encoded_lines)?;
    let ws = ws_lock.workspace();
    let replica = ws_lock.binding().replica;
    let folder = paths::validated_replica_folder(ws, replica)?;
    let segments = paths::replica_segments(ws, &folder)?;
    for segment in &segments {
        repair_board_tail(segment, &ws.settings.clock, &ws.settings.failpoints)?;
    }
    let path = active_segment_in(ws, &folder, &segments)?;
    if encoded_lines.is_empty() {
        return Ok(path);
    }

    let failpoints = &ws.settings.failpoints;
    if let Some(parent) = path.parent() {
        private_dirs(parent, failpoints)?;
    }
    let mut data = Vec::with_capacity(total);
    for line in encoded_lines {
        data.extend_from_slice(line);
    }

    let mut file = open_board_segment_append(&path)?;
    let began = file
        .seek(SeekFrom::End(0))
        .map_err(|err| IoError::at(&err, &path))?;
    if began == 0 && segments.iter().all(|segment| *segment == path) {
        flush_up_to(&path, ws_lock.store().dir(), failpoints)?;
    } else if began == 0 {
        flush_parent(&path, failpoints)?;
    }

    // Final pre-append cancellation/deadline check immediately before committing the first byte.
    ws.settings.git.check()?;

    let mut rest: &[u8] = &data;
    if failpoints.has("append.mid") {
        let (half, after) = data.split_at(data.len() / 2);
        file.write_all(half)
            .map_err(|err| IoError::at(&err, &path))?;
        file.flush().map_err(|err| IoError::at(&err, &path))?;
        if failpoints.hit("append.mid") == Some(Fired::TornSigkill) {
            fsync(&file, &path)?;
            kill_self();
        }
        rest = after;
    }
    file.write_all(rest)
        .map_err(|err| IoError::at(&err, &path))?;
    fsync(&file, &path)?;
    ws.record_commit();
    Ok(path)
}
