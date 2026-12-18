use std::io;
use std::path::Path;
use std::time::Duration;

use beadroll_core::board::{BoardJournal, BoardProjection};
use beadroll_core::id::ReplicaId;
use beadroll_git::IoError;
use rustix::fs::AtFlags;

use super::super::io::open_existing_dir_nofollow;
use super::super::rekey::rekey_stage_dir_name;
use super::super::{BoardBinding, BoardStore};
use super::{pin_board_events, replay_segments_into, try_read_cache};
use crate::error::Error;
use crate::fs::{LockedFile, OwnerLock};
use crate::layout;

const READONLY_RETRY_DELAYS_MS: [u64; 7] = [2, 4, 8, 16, 32, 64, 128];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColdReplayPolicy {
    Allow,
    CacheOnly,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BoardLockStatus {
    Available,
    Busy,
}

/// Non-blocking check of whether `transport.lock` or `lock` (`ws.lock`) is currently held or
/// inaccessible. Any acquired probe lock is unlocked and closed immediately.
pub fn board_lock_status(store: &BoardStore) -> BoardLockStatus {
    for file in [layout::BOARD_TRANSPORT_LOCK, layout::LOCK] {
        let path = store.dir().join(file);
        match LockedFile::try_open_existing(&path) {
            Ok(OwnerLock::Acquired(guard)) => drop(guard),
            Ok(OwnerLock::Busy | OwnerLock::Missing) | Err(_) => return BoardLockStatus::Busy,
        }
    }
    BoardLockStatus::Available
}

fn active_committed_rekey_exists(store_dir: &Path, replica: ReplicaId) -> Result<bool, Error> {
    let store_fd = open_existing_dir_nofollow(store_dir)?;
    let name = rekey_stage_dir_name(replica);
    let path = store_dir.join(&name);
    match rustix::fs::statat(&store_fd, &name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(_) => Ok(true),
        Err(rustix::io::Errno::NOENT) => Ok(false),
        Err(err) => Err(IoError::at(&io::Error::from(err), &path).into()),
    }
}

fn is_not_found_error(err: &Error) -> bool {
    matches!(
        err,
        Error::Io(io_err) if io_err.errno == Some(rustix::io::Errno::NOENT.raw_os_error())
    )
}

fn read_snapshot_once(
    store: &BoardStore,
    cold_replay: ColdReplayPolicy,
) -> Result<Option<BoardProjection>, Error> {
    let ws = store.workspace();
    let events = pin_board_events(ws)?;
    if let Some(build) = ws.settings.build.as_deref()
        && let Some(hit) = try_read_cache(store, ws, &events, build)
    {
        return Ok(Some(hit));
    }
    if cold_replay == ColdReplayPolicy::CacheOnly {
        return Ok(None);
    }
    let mut journal = BoardJournal::new();
    let (projection, _) = replay_segments_into(ws, &events, &mut journal)?;
    Ok(Some(projection))
}

/// Load a board projection strictly read-only together with the exact verified `BoardBinding`
/// observed consistently across the snapshot load. With [`ColdReplayPolicy::CacheOnly`], returns
/// `Ok(None)` immediately on a cache miss instead of replaying segments.
pub fn load_board_snapshot_readonly_with_policy(
    store: &BoardStore,
    cold_replay: ColdReplayPolicy,
) -> Result<Option<(BoardBinding, BoardProjection)>, Error> {
    let ws = store.workspace();
    let max_attempts = READONLY_RETRY_DELAYS_MS.len() + 1;
    let mut last_saw_unfinished_rekey = false;

    for attempt in 0..max_attempts {
        ws.settings.git.check()?;
        ws.settings
            .failpoints
            .hit("projection.before-readonly-attempt");
        let before = store.read_verified_binding()?;
        if active_committed_rekey_exists(store.dir(), before.replica)? {
            last_saw_unfinished_rekey = true;
            if let Some(&delay_ms) = READONLY_RETRY_DELAYS_MS.get(attempt) {
                ws.settings.git.sleep_for(Duration::from_millis(delay_ms))?;
                continue;
            }
            break;
        }

        let snapshot = read_snapshot_once(store, cold_replay);
        let after = store.read_verified_binding()?;
        let rekey_after = active_committed_rekey_exists(store.dir(), after.replica)?;
        let binding_changed =
            after.binding_epoch != before.binding_epoch || after.replica != before.replica;
        last_saw_unfinished_rekey = rekey_after;

        match snapshot {
            Ok(Some(projection)) if !binding_changed && !rekey_after => {
                ws.settings.git.check()?;
                return Ok(Some((after, projection)));
            }
            Ok(None) if !binding_changed && !rekey_after => {
                ws.settings.git.check()?;
                return Ok(None);
            }
            Ok(_) => {}
            Err(err) if is_not_found_error(&err) => {
                if !binding_changed && !rekey_after && attempt + 1 >= max_attempts {
                    return Err(err);
                }
            }
            Err(err) => return Err(err),
        }

        if let Some(&delay_ms) = READONLY_RETRY_DELAYS_MS.get(attempt) {
            ws.settings.git.sleep_for(Duration::from_millis(delay_ms))?;
        }
    }

    if last_saw_unfinished_rekey {
        return Err(Error::Config(format!(
            "board {} has an unfinished rekey pending recovery; run `bead board sync` to finish recovery",
            store.dir().display()
        )));
    }
    Err(Error::Config(format!(
        "board {} changed binding epoch during read-only projection load; retry",
        store.dir().display()
    )))
}

/// Load a board projection strictly read-only together with the exact verified `BoardBinding`
/// observed consistently across the snapshot load.
pub fn load_board_snapshot_readonly(
    store: &BoardStore,
) -> Result<(BoardBinding, BoardProjection), Error> {
    load_board_snapshot_readonly_with_policy(store, ColdReplayPolicy::Allow)?.ok_or_else(|| {
        Error::Config(format!(
            "board {} snapshot could not be loaded",
            store.dir().display()
        ))
    })
}

/// Load a board projection strictly read-only: uses a validated `board-projection` snapshot cache
/// when current, otherwise replays segments in memory without ever writing to disk. Verifies
/// binding epoch and absence of an active committed `.rekey-<replica>` around snapshot acquisition
/// with bounded, cancellable backoff so live rekeys or concurrent segment unlinks settle cleanly
/// without exposing duplicate half-promoted state.
pub fn load_board_projection_readonly(store: &BoardStore) -> Result<BoardProjection, Error> {
    load_board_snapshot_readonly(store).map(|(_, projection)| projection)
}
