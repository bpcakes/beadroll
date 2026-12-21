use beadroll_core::board::{BoardCaller, BoardCursor, BoardInboxDelta};
use beadroll_git::{Cancel, Deadline};
use beadroll_store::{BoardStore, commit_board_inbox_delivery_locked};

use super::with_locked_board_projection;
use crate::error::Error;

/// Commit a board inbox delivery (or refresh `last_used_ms` on an empty delivery) under `ws.lock`,
/// guaranteeing that any loaded `BoardProjection` and replay `BoardJournal` drop strictly outside
/// the lock on both success and error paths.
pub fn commit_board_inbox(
    store: &BoardStore,
    caller: &BoardCaller,
    seed_cursor: &BoardCursor,
    delta: &BoardInboxDelta,
    now_ms: u64,
    lock_deadline: Deadline,
    cancel: Option<&Cancel>,
) -> Result<BoardCursor, Error> {
    with_locked_board_projection(store, lock_deadline, cancel, |ws_lock, projection| {
        let persisted = commit_board_inbox_delivery_locked(
            ws_lock,
            projection,
            caller,
            seed_cursor,
            delta,
            now_ms,
        )?;
        Ok(persisted)
    })
}
