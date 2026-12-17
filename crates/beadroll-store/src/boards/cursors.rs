use std::fs::File;
use std::io::{self, Read as _};
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};

use beadroll_core::board::{
    BoardCaller, BoardCursor, BoardInboxDelta, BoardProjection, DeliveryCaps,
};
use beadroll_git::IoError;
use rustix::fs::{AtFlags, FileType, Mode, OFlags};
use rustix::process::{Pid, test_kill_process};

use super::io::{
    dir_entry_names_at, open_existing_subdir_nofollow, open_or_create_private_subdir_nofollow,
    read_regular_json_at, write_existing_atomic_in_dir, write_existing_cache_parts_in_dir,
};
use super::{BoardStore, BoardWsLock};
use crate::error::Error;
use crate::fs::flush_dir;
use crate::layout;

pub const SESSION_CURSOR_MAX_AGE_MS: u64 = 30 * 24 * 60 * 60 * 1_000;
const PRUNE_INTERVAL_MS: u64 = 24 * 60 * 60 * 1_000;
const LAST_PRUNE_FILE: &str = ".last-prune";
const MAX_BOARD_CURSOR_BYTES: u64 = 16 * 1024 * 1024;
const MAX_PRUNE_STAMP_BYTES: u64 = 64;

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
    load_cursor_from_store(store, projection, caller, now_ms, DeliveryCaps::default())
}

pub fn load_board_cursor_locked(
    lock: &BoardWsLock<'_>,
    projection: &BoardProjection,
    caller: &BoardCaller,
    now_ms: u64,
) -> Result<BoardCursor, Error> {
    load_cursor_from_store(
        lock.store(),
        projection,
        caller,
        now_ms,
        DeliveryCaps::default(),
    )
}

pub fn save_board_cursor_locked(
    lock: &BoardWsLock<'_>,
    cursor: &BoardCursor,
) -> Result<BoardCursor, Error> {
    let file_name = format!("{}.json", beadroll_core::board::caller_hash(&cursor.caller));
    let target_hint = cursors_dir(lock.store()).join(&file_name);
    cursor.validate().map_err(|err| {
        Error::Config(format!(
            "{}: invalid board cursor ({err})",
            target_hint.display()
        ))
    })?;
    let (persisted, bytes) = cursor
        .encode_bounded(MAX_BOARD_CURSOR_BYTES as usize)
        .map_err(|err| {
            Error::Config(format!(
                "{}: failed to encode board cursor ({err})",
                target_hint.display()
            ))
        })?;
    let failpoints = &lock.workspace().settings.failpoints;
    let (dir_fd, dir_path) = open_or_create_private_subdir_nofollow(
        lock.store().dir(),
        layout::BOARD_CURSORS,
        failpoints,
    )?;
    write_existing_atomic_in_dir(
        dir_fd,
        &dir_path,
        &file_name,
        &bytes,
        MAX_BOARD_CURSOR_BYTES,
        failpoints,
    )?;
    Ok(persisted)
}

/// Commit a planned inbox delivery under `ws.lock`.
///
/// Pass the caller's plan-time `seed_cursor` so a first-ever commit preserves its once-only
/// creation baseline rather than re-seeding against history that arrived during rendering.
/// If another process already persisted a cursor file for this caller, the on-disk cursor is
/// reloaded and merged instead.
pub fn commit_board_inbox_delivery_locked(
    lock: &BoardWsLock<'_>,
    projection: &BoardProjection,
    caller: &BoardCaller,
    seed_cursor: &BoardCursor,
    delta: &BoardInboxDelta,
    now_ms: u64,
) -> Result<BoardCursor, Error> {
    commit_board_inbox_delivery_with_caps_locked(
        lock,
        projection,
        caller,
        seed_cursor,
        delta,
        now_ms,
        DeliveryCaps::default(),
    )
}

pub fn commit_board_inbox_delivery_with_caps_locked(
    lock: &BoardWsLock<'_>,
    projection: &BoardProjection,
    caller: &BoardCaller,
    seed_cursor: &BoardCursor,
    delta: &BoardInboxDelta,
    now_ms: u64,
    caps: DeliveryCaps,
) -> Result<BoardCursor, Error> {
    if !seed_cursor.matches_caller(caller) {
        return Err(Error::Config(format!(
            "plan-time cursor caller {:?} does not match {:?}",
            seed_cursor.caller,
            caller.key()
        )));
    }
    let mut cursor = match read_existing_cursor_from_store(lock.store(), caller)? {
        Some(existing) => existing,
        None => seed_cursor.clone(),
    };
    cursor.apply_delivery_delta_with_caps(projection, caller, delta, now_ms, caps);
    let persisted = save_board_cursor_locked(lock, &cursor)?;
    // Throttled best-effort pruning: never fail an already-committed delivery or parse all
    // cursor files on every commit.
    let _ = maybe_prune_stale_session_cursors_locked(lock, now_ms);
    Ok(persisted)
}

fn maybe_prune_stale_session_cursors_locked(
    lock: &BoardWsLock<'_>,
    now_ms: u64,
) -> Result<usize, Error> {
    let Some((dir_fd, dir_path)) =
        open_existing_subdir_nofollow(lock.store().dir(), layout::BOARD_CURSORS)?
    else {
        return Ok(0);
    };
    // Clock-backward safe throttle: treat a future-dated stamp (last_ms > now_ms) as stale.
    if let Some(last_ms) = read_last_prune_ms(&dir_fd)
        && last_ms <= now_ms
        && now_ms - last_ms < PRUNE_INTERVAL_MS
    {
        return Ok(0);
    }
    let removed = prune_in_pinned_dir(lock, &dir_fd, &dir_path, now_ms)?;
    let stamp = now_ms.to_string();
    let _ = write_existing_cache_parts_in_dir(
        &dir_fd,
        &dir_path,
        LAST_PRUNE_FILE,
        &[stamp.as_bytes()],
        &lock.workspace().settings.failpoints,
    );
    Ok(removed)
}

pub fn prune_stale_session_cursors_locked(
    lock: &BoardWsLock<'_>,
    now_ms: u64,
) -> Result<usize, Error> {
    let Some((dir_fd, dir_path)) =
        open_existing_subdir_nofollow(lock.store().dir(), layout::BOARD_CURSORS)?
    else {
        return Ok(0);
    };
    prune_in_pinned_dir(lock, &dir_fd, &dir_path, now_ms)
}

fn prune_in_pinned_dir(
    lock: &BoardWsLock<'_>,
    dir_fd: &OwnedFd,
    dir_path: &Path,
    now_ms: u64,
) -> Result<usize, Error> {
    let entries = dir_entry_names_at(dir_fd, dir_path)?;
    let mut removed = 0usize;
    let mut last_removed: Option<PathBuf> = None;

    for name in entries {
        if let Some(pid) = abandoned_cursor_temp_pid(&name) {
            if test_kill_process(pid) == Err(rustix::io::Errno::SRCH)
                && let Ok(stat) = rustix::fs::statat(dir_fd, &name, AtFlags::SYMLINK_NOFOLLOW)
                && FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile
            {
                let _ = rustix::fs::unlinkat(dir_fd, &name, AtFlags::empty());
            }
            continue;
        }
        if name.starts_with('.') || !name.ends_with(".json") {
            continue;
        }
        let Ok(Some(obj)) = read_regular_json_at(dir_fd, dir_path, &name, MAX_BOARD_CURSOR_BYTES)
        else {
            continue;
        };
        let Ok(cursor) = BoardCursor::decode_object(&obj) else {
            continue;
        };
        if !cursor.caller.starts_with("session:") {
            continue;
        }
        let expected_name = format!("{}.json", beadroll_core::board::caller_hash(&cursor.caller));
        if name != expected_name {
            continue;
        }
        if now_ms.saturating_sub(cursor.last_used_ms) <= SESSION_CURSOR_MAX_AGE_MS {
            continue;
        }
        match rustix::fs::unlinkat(dir_fd, &name, AtFlags::empty()) {
            Ok(()) => {
                removed += 1;
                last_removed = Some(dir_path.join(&name));
            }
            Err(rustix::io::Errno::NOENT) => {}
            Err(err) => {
                return Err(IoError::at(&io::Error::from(err), dir_path.join(&name)).into());
            }
        }
    }

    if let Some(target) = last_removed {
        flush_dir(
            dir_path,
            Some(dir_fd),
            &target,
            &lock.workspace().settings.failpoints,
        )?;
    }

    Ok(removed)
}

fn abandoned_cursor_temp_pid(name: &str) -> Option<Pid> {
    // PreparedBoardFile temp names have the shape `.{target}.{pid}-{seq}.tmp`.
    let inner = name.strip_prefix('.')?.strip_suffix(".tmp")?;
    let (_, pid_seq) = inner.rsplit_once('.')?;
    let (pid_str, seq_str) = pid_seq.split_once('-')?;
    if seq_str.is_empty() || !seq_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let pid: u32 = pid_str.parse().ok()?;
    if pid.to_string() != pid_str {
        return None;
    }
    Pid::from_raw(i32::try_from(pid).ok()?)
}

fn read_last_prune_ms(dir_fd: &OwnedFd) -> Option<u64> {
    let fd = rustix::fs::openat(
        dir_fd,
        LAST_PRUNE_FILE,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
        Mode::empty(),
    )
    .ok()?;
    let file = File::from(fd);
    let meta = file.metadata().ok()?;
    if !meta.file_type().is_file() || meta.len() > MAX_PRUNE_STAMP_BYTES {
        return None;
    }
    let mut text = String::new();
    file.take(MAX_PRUNE_STAMP_BYTES)
        .read_to_string(&mut text)
        .ok()?;
    text.trim().parse::<u64>().ok()
}

fn read_existing_cursor_from_store(
    store: &BoardStore,
    caller: &BoardCaller,
) -> Result<Option<BoardCursor>, Error> {
    let Some((dir_fd, dir_path)) =
        open_existing_subdir_nofollow(store.dir(), layout::BOARD_CURSORS)?
    else {
        return Ok(None);
    };
    read_cursor_at(&dir_fd, &dir_path, caller)
}

fn load_cursor_from_store(
    store: &BoardStore,
    projection: &BoardProjection,
    caller: &BoardCaller,
    now_ms: u64,
    caps: DeliveryCaps,
) -> Result<BoardCursor, Error> {
    let Some((dir_fd, dir_path)) =
        open_existing_subdir_nofollow(store.dir(), layout::BOARD_CURSORS)?
    else {
        return Ok(BoardCursor::seed_initial_with_caps(
            projection, caller, now_ms, caps,
        ));
    };

    if let Some(cursor) = read_cursor_at(&dir_fd, &dir_path, caller)? {
        return Ok(cursor);
    }

    // A brand-new session:* cursor seeds strictly from handle:<handle> (if present on disk)
    // or a fresh creation baseline, never from sibling session:* cursors.
    if caller.is_session()
        && let Some(handle_caller) = caller.handle_caller()
        && let Some(handle_cursor) = read_cursor_at(&dir_fd, &dir_path, &handle_caller)?
    {
        return Ok(BoardCursor::seeded_from_handle(
            &handle_cursor,
            caller,
            now_ms,
        ));
    }

    Ok(BoardCursor::seed_initial_with_caps(
        projection, caller, now_ms, caps,
    ))
}

fn read_cursor_at(
    dir_fd: &OwnedFd,
    dir_path: &Path,
    caller: &BoardCaller,
) -> Result<Option<BoardCursor>, Error> {
    let name = cursor_file_name(caller);
    let path = dir_path.join(&name);
    let Some(obj) = read_regular_json_at(dir_fd, dir_path, &name, MAX_BOARD_CURSOR_BYTES)? else {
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
