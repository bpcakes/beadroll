use std::fs::File;
use std::io::{self, Read as _, Write as _};
use std::path::Path;
use std::time::Duration;

use beadroll_core::board::{BoardJournal, BoardProjection};
use beadroll_core::id::ReplicaId;
use beadroll_core::time::parse_timestamp_nanos;
use beadroll_git::IoError;
use rustix::fs::{AtFlags, Mode, OFlags, fchmod, openat};

use super::super::io::open_existing_dir_nofollow;
use super::super::meta::BoardMeta;
use super::super::rekey::rekey_stage_dir_name;
use super::super::{BoardBinding, BoardStore};
use super::{pin_board_events, replay_segments_into, try_read_cache};
use crate::error::Error;
use crate::fs::{LockedFile, OwnerLock};
use crate::layout;

const READONLY_RETRY_DELAYS_MS: [u64; 7] = [2, 4, 8, 16, 32, 64, 128];
const MAX_PULL_ATTEMPT_BYTES: u64 = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColdReplayPolicy {
    Allow,
    CacheOnly,
    AllowIfRemaining(Duration),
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

fn is_timestamp_fresh(ts_ns: i128, now_ns: i128, throttle: Duration) -> bool {
    let throttle_ns = i128::try_from(throttle.as_nanos()).unwrap_or(i128::MAX);
    // Clock-backward safe: treat future-dated timestamps (ts_ns > now_ns) as stale.
    ts_ns <= now_ns && (now_ns - ts_ns) < throttle_ns
}

fn read_hook_pull_attempt_ns(store_dir: &Path) -> Option<i128> {
    let dir_fd = open_existing_dir_nofollow(store_dir).ok()?;
    let fd = openat(
        &dir_fd,
        layout::BOARD_HOOK_PULL_ATTEMPT,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
        Mode::empty(),
    )
    .ok()?;
    let mut file = File::from(fd);
    let meta = file.metadata().ok()?;
    if !meta.file_type().is_file() || meta.len() > MAX_PULL_ATTEMPT_BYTES {
        return None;
    }
    let mut text = String::new();
    file.read_to_string(&mut text).ok()?;
    text.trim().parse::<i128>().ok()
}

/// Check whether either `meta.json.last_sync` or the disposable `hook-pull-attempt` stamp is
/// within `throttle` of `now_ns` (clock-backward safe).
pub fn is_board_pull_fresh(store_dir: &Path, now_ns: i128, throttle: Duration) -> bool {
    if let Ok(meta) = BoardMeta::read(store_dir)
        && let Some(last_sync) = meta.last_sync.as_deref()
        && let Some(last_ns) = parse_timestamp_nanos(last_sync)
        && is_timestamp_fresh(last_ns, now_ns, throttle)
    {
        return true;
    }
    read_hook_pull_attempt_ns(store_dir)
        .is_some_and(|attempt_ns| is_timestamp_fresh(attempt_ns, now_ns, throttle))
}

/// Best-effort record of a hook pull attempt timestamp (`0600`, no-follow) so a hanging or
/// unreachable remote throttles subsequent prompts without modifying Format 2 `meta.json`.
pub fn record_hook_pull_attempt(store_dir: &Path, now_ns: i128) {
    let Ok(dir_fd) = open_existing_dir_nofollow(store_dir) else {
        return;
    };
    let mode = Mode::from_raw_mode(0o600);
    let Ok(fd) = openat(
        &dir_fd,
        layout::BOARD_HOOK_PULL_ATTEMPT,
        OFlags::WRONLY | OFlags::CREATE | OFlags::TRUNC | OFlags::CLOEXEC | OFlags::NOFOLLOW,
        mode,
    ) else {
        return;
    };
    let _ = fchmod(&fd, mode);
    let mut file = File::from(fd);
    if file.metadata().is_ok_and(|meta| meta.file_type().is_file()) {
        let _ = file.write_all(now_ns.to_string().as_bytes());
    }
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
    match cold_replay {
        ColdReplayPolicy::Allow => {}
        ColdReplayPolicy::CacheOnly => return Ok(None),
        ColdReplayPolicy::AllowIfRemaining(min_remaining) => {
            if ws
                .settings
                .git
                .deadline()
                .remaining()
                .is_some_and(|rem| rem < min_remaining)
            {
                return Ok(None);
            }
        }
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
