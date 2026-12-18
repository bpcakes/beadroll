use beadroll_core::board::{BoardCaller, BoardCursor, BoardInboxDelta};
use beadroll_git::{Cancel, Deadline};
use beadroll_store::{BoardStore, commit_board_inbox_delivery_locked};

use crate::error::Error;
use crate::tx::with_board_lock_deferred;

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
    with_board_lock_deferred(store, lock_deadline, cancel, |ws_lock, deferred| {
        let proj_guard = deferred.board_projection_locked(ws_lock)?;
        let Some(projection) = proj_guard.as_ref() else {
            return Err(Error::Validation(
                "missing board projection under ws.lock".to_owned(),
            ));
        };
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
