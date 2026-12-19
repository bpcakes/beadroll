use std::path::PathBuf;

use beadroll_core::board::BOARD_MAX_EVENT_BYTES;

use super::BoardWsLock;
use crate::error::Error;
use crate::journal::SegmentAppend;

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

/// Append pre-validated Format 2 JSONL event lines to the board store's active own-replica
/// segment while holding `ws.lock`, repairing existing segment tails via the bounded classifier.
pub fn append_board_events_locked(
    ws_lock: &BoardWsLock<'_>,
    encoded_lines: &[Vec<u8>],
) -> Result<PathBuf, Error> {
    let total = validate_encoded_lines(encoded_lines)?;
    let target = SegmentAppend::board(ws_lock)?;
    if encoded_lines.is_empty() {
        return Ok(target.path);
    }

    target.ensure_parent()?;
    let mut data = Vec::with_capacity(total);
    for line in encoded_lines {
        data.extend_from_slice(line);
    }
    target.write(&data)
}
