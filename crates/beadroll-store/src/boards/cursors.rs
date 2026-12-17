use std::ffi::OsStr;
use std::io;
use std::path::{Path, PathBuf};

use beadroll_core::board::{
    BoardCaller, BoardCursor, BoardInboxDelta, BoardProjection, DeliveryCaps,
};
use beadroll_git::IoError;
use rustix::fs::AtFlags;

use super::BoardStore;
use super::BoardWsLock;
use super::io::{open_existing_dir_nofollow, read_regular_json, write_existing_atomic};
use crate::error::Error;
use crate::fs::{dir_entries, flush_dir, private_dir, reject_symlink_dir};
use crate::layout;

pub const SESSION_CURSOR_MAX_AGE_MS: u64 = 30 * 24 * 60 * 60 * 1_000;
const MAX_BOARD_CURSOR_BYTES: u64 = 16 * 1024 * 1024;

pub fn cursor_file_name(caller: &BoardCaller) -> String {
    format!("{}.json", caller.hash())
}

pub fn cursors_dir(store: &BoardStore) -> PathBuf {
    store.dir().join(layout::BOARD_CURSORS)
}

pub fn load_board_cursor_readonly(
    store: &BoardStore,
    projection: &BoardProjection,
    caller: &BoardCaller,
    now_ms: u64,
) -> Result<BoardCursor, Error> {
    load_cursor_from_dir(&cursors_dir(store), projection, caller, now_ms)
}

pub fn load_board_cursor_locked(
    lock: &BoardWsLock<'_>,
    projection: &BoardProjection,
    caller: &BoardCaller,
    now_ms: u64,
) -> Result<BoardCursor, Error> {
    load_cursor_from_dir(&cursors_dir(lock.store()), projection, caller, now_ms)
}

pub fn save_board_cursor_locked(lock: &BoardWsLock<'_>, cursor: &BoardCursor) -> Result<(), Error> {
    cursor
        .validate()
        .map_err(|err| Error::Config(format!("invalid board cursor: {err}")))?;
    let bytes = cursor
        .encode()
        .map_err(|err| Error::Config(format!("failed to encode board cursor: {err}")))?;
    let dir = cursors_dir(lock.store());
    reject_symlink_dir(&dir)?;
    let failpoints = &lock.workspace().settings.failpoints;
    private_dir(&dir, failpoints)?;
    let file_name = format!("{}.json", beadroll_core::board::caller_hash(&cursor.caller));
    write_existing_atomic(&dir, &file_name, &bytes, MAX_BOARD_CURSOR_BYTES, failpoints)
}

pub fn commit_board_inbox_delivery_locked(
    lock: &BoardWsLock<'_>,
    projection: &BoardProjection,
    caller: &BoardCaller,
    delta: &BoardInboxDelta,
    now_ms: u64,
) -> Result<BoardCursor, Error> {
    commit_board_inbox_delivery_with_caps_locked(
        lock,
        projection,
        caller,
        delta,
        now_ms,
        DeliveryCaps::default(),
    )
}

pub fn commit_board_inbox_delivery_with_caps_locked(
    lock: &BoardWsLock<'_>,
    projection: &BoardProjection,
    caller: &BoardCaller,
    delta: &BoardInboxDelta,
    now_ms: u64,
    caps: DeliveryCaps,
) -> Result<BoardCursor, Error> {
    let mut cursor = load_board_cursor_locked(lock, projection, caller, now_ms)?;
    cursor.apply_delivery_delta_with_caps(projection, caller, delta, now_ms, caps);
    save_board_cursor_locked(lock, &cursor)?;
    prune_stale_session_cursors_locked(lock, now_ms)?;
    Ok(cursor)
}

pub fn prune_stale_session_cursors_locked(
    lock: &BoardWsLock<'_>,
    now_ms: u64,
) -> Result<usize, Error> {
    let dir = cursors_dir(lock.store());
    match std::fs::symlink_metadata(&dir) {
        Ok(meta) if meta.file_type().is_dir() => {}
        Ok(_) => {
            return Err(Error::io_message(format!(
                "refusing to use non-directory cursor path: {}",
                dir.display()
            )));
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(err) => return Err(IoError::at(&err, &dir).into()),
    }

    let dir_fd = open_existing_dir_nofollow(&dir)?;
    let entries = dir_entries(&dir)?;
    let mut removed = 0usize;
    let mut last_removed: Option<PathBuf> = None;

    for path in entries {
        let Some(name) = path.file_name().and_then(OsStr::to_str) else {
            continue;
        };
        if name.starts_with('.') || !name.ends_with(".json") {
            continue;
        }
        let Ok(Some(obj)) = read_regular_json(&path, MAX_BOARD_CURSOR_BYTES) else {
            continue;
        };
        let Ok(cursor) = BoardCursor::decode_object(&obj) else {
            continue;
        };
        if !cursor.caller.starts_with("session:") {
            continue;
        }
        if now_ms.saturating_sub(cursor.last_used_ms) <= SESSION_CURSOR_MAX_AGE_MS {
            continue;
        }
        match rustix::fs::unlinkat(&dir_fd, name, AtFlags::empty()) {
            Ok(()) => {
                removed += 1;
                last_removed = Some(path);
            }
            Err(rustix::io::Errno::NOENT) => {}
            Err(err) => return Err(IoError::at(&io::Error::from(err), &path).into()),
        }
    }

    if let Some(target) = last_removed {
        flush_dir(
            &dir,
            Some(&dir_fd),
            &target,
            &lock.workspace().settings.failpoints,
        )?;
    }

    Ok(removed)
}

fn load_cursor_from_dir(
    dir: &Path,
    projection: &BoardProjection,
    caller: &BoardCaller,
    now_ms: u64,
) -> Result<BoardCursor, Error> {
    match std::fs::symlink_metadata(dir) {
        Ok(meta) if meta.file_type().is_dir() => {}
        Ok(_) => {
            return Err(Error::io_message(format!(
                "refusing to use non-directory cursor path: {}",
                dir.display()
            )));
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Ok(BoardCursor::seed_initial(projection, caller, now_ms));
        }
        Err(err) => return Err(IoError::at(&err, dir).into()),
    }

    if let Some(cursor) = read_cursor_for(dir, caller)? {
        return Ok(cursor);
    }

    // A brand-new session:* cursor seeds strictly from handle:<handle> (if present on disk)
    // or a fresh creation baseline, never from sibling session:* cursors.
    if caller.is_session()
        && let Some(handle_caller) = caller.handle_caller()
        && let Some(handle_cursor) = read_cursor_for(dir, &handle_caller)?
    {
        return Ok(BoardCursor::seeded_from_handle(
            &handle_cursor,
            caller,
            now_ms,
        ));
    }

    Ok(BoardCursor::seed_initial(projection, caller, now_ms))
}

fn read_cursor_for(dir: &Path, caller: &BoardCaller) -> Result<Option<BoardCursor>, Error> {
    let path = dir.join(cursor_file_name(caller));
    let Some(obj) = read_regular_json(&path, MAX_BOARD_CURSOR_BYTES)? else {
        return Ok(None);
    };
    let cursor = BoardCursor::decode_object(&obj).map_err(|err| {
        Error::Config(format!(
            "{}: unreadable board cursor ({err}); remove it to start again from the 24-hour baseline",
            path.display()
        ))
    })?;
    if !cursor.matches_caller(caller) {
        return Ok(None);
    }
    Ok(Some(cursor))
}
