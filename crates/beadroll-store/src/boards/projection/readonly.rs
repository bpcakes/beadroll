use std::fs::File;
use std::io::{self, Read as _};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use beadroll_core::board::{BoardJournal, BoardProjection};
use beadroll_core::id::{EventId, ReplicaId};
use beadroll_core::time::parse_timestamp_nanos;
use beadroll_git::IoError;
use rustix::fs::{AtFlags, Mode, OFlags, openat};

use super::super::io::{open_existing_dir_nofollow, write_existing_cache_parts};
use super::super::meta::BoardMeta;
use super::super::rekey::rekey_stage_dir_name;
use super::super::{BoardBinding, BoardStore};
use super::{
    PinnedBoardEvents, ProjectionRead, ReadSegments, pin_board_events, read_segments_into,
    try_read_cache, verify_sources,
};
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

fn timestamp_fresh_remaining(ts_ns: i128, now_ns: i128, throttle: Duration) -> Option<Duration> {
    let throttle_ns = i128::try_from(throttle.as_nanos()).unwrap_or(i128::MAX);
    // Clock-backward safe: treat future-dated timestamps (ts_ns > now_ns) as stale.
    if ts_ns <= now_ns && now_ns.saturating_sub(ts_ns) < throttle_ns {
        let rem_ns = (throttle_ns - now_ns.saturating_sub(ts_ns)) as u128;
        return Some(Duration::from_nanos(
            u64::try_from(rem_ns).unwrap_or(u64::MAX),
        ));
    }
    None
}

fn is_timestamp_fresh(ts_ns: i128, now_ns: i128, throttle: Duration) -> bool {
    timestamp_fresh_remaining(ts_ns, now_ns, throttle).is_some()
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

/// Check whether `meta.json.last_sync` is within `throttle` of `now_ns` (clock-backward safe),
/// returning the remaining freshness duration when fresh.
pub fn is_board_last_sync_fresh(
    store_dir: &Path,
    now_ns: i128,
    throttle: Duration,
) -> Option<Duration> {
    let meta = BoardMeta::read(store_dir).ok()?;
    let last_sync = meta.last_sync.as_deref()?;
    let last_ns = parse_timestamp_nanos(last_sync)?;
    timestamp_fresh_remaining(last_ns, now_ns, throttle)
}

/// Check whether either `meta.json.last_sync` or the disposable `hook-pull-attempt` stamp is
/// within `throttle` of `now_ns` (clock-backward safe).
pub fn is_board_pull_fresh(store_dir: &Path, now_ns: i128, throttle: Duration) -> bool {
    if is_board_last_sync_fresh(store_dir, now_ns, throttle).is_some() {
        return true;
    }
    read_hook_pull_attempt_ns(store_dir)
        .is_some_and(|attempt_ns| is_timestamp_fresh(attempt_ns, now_ns, throttle))
}

/// Best-effort atomic record of a hook pull attempt timestamp (`0600`, no-follow temp file +
/// rename) so a hanging or unreachable remote throttles subsequent prompts without modifying
/// Format 2 `meta.json`, blocking on FIFOs, or truncating hard-linked targets.
pub fn record_hook_pull_attempt(store: &BoardStore, now_ns: i128) {
    let text = now_ns.to_string();
    let _ = write_existing_cache_parts(
        store.dir(),
        layout::BOARD_HOOK_PULL_ATTEMPT,
        &[text.as_bytes()],
        &store.workspace().settings.failpoints,
    );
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

pub struct BoardReadSnapshot {
    binding: BoardBinding,
    projection: Arc<BoardProjection>,
    sources: ReadSegments,
    written: Option<i128>,
}

impl BoardReadSnapshot {
    pub fn binding(&self) -> &BoardBinding {
        &self.binding
    }

    pub fn projection(&self) -> &Arc<BoardProjection> {
        &self.projection
    }
}

fn read_snapshot_once(
    store: &BoardStore,
    events: &PinnedBoardEvents,
    cold_replay: ColdReplayPolicy,
) -> Result<Option<ProjectionRead>, Error> {
    let ws = store.workspace();
    if let Some(build) = ws.settings.build.as_deref()
        && let Some(hit) = try_read_cache(store, ws, events, build)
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
    let sources = read_segments_into(ws, events, &mut journal)?;
    Ok(Some(ProjectionRead {
        projection: journal.replay(),
        sources,
        written: None,
    }))
}

fn read_snapshot_with_anchor_once(
    store: &BoardStore,
    anchor: EventId,
) -> Result<(BoardProjection, BoardProjection), Error> {
    let ws = store.workspace();
    let events = pin_board_events(ws)?;
    let mut journal = BoardJournal::new();
    read_segments_into(ws, &events, &mut journal)?;
    Ok(journal.replay_with_anchor(anchor))
}

fn load_readonly_consistent<T>(
    store: &BoardStore,
    mut read_once: impl FnMut(&BoardStore, &BoardBinding) -> Result<Option<T>, Error>,
) -> Result<Option<(BoardBinding, T)>, Error> {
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

        let snapshot = read_once(store, &before);
        let after = store.read_verified_binding()?;
        let rekey_after = active_committed_rekey_exists(store.dir(), after.replica)?;
        let binding_changed = after != before;
        last_saw_unfinished_rekey = rekey_after;

        match snapshot {
            Ok(Some(value)) if !binding_changed && !rekey_after => {
                ws.settings.git.check()?;
                return Ok(Some((after, value)));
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
/// observed consistently across the snapshot load. With [`ColdReplayPolicy::CacheOnly`], returns
/// `Ok(None)` immediately on a cache miss instead of replaying segments.
pub fn load_board_snapshot_readonly_with_policy(
    store: &BoardStore,
    cold_replay: ColdReplayPolicy,
) -> Result<Option<(BoardBinding, BoardProjection)>, Error> {
    let loaded = load_readonly_consistent(store, |s, _| {
        read_snapshot_once(s, &pin_board_events(s.workspace())?, cold_replay)
    })?;
    Ok(loaded.map(|(binding, read)| (binding, read.projection)))
}

/// Load both the current board projection and the exact causal-prefix projection at `anchor`
/// from one binding-epoch-verified read-only replay of the local board segments.
pub fn load_board_snapshot_with_anchor_readonly(
    store: &BoardStore,
    anchor: EventId,
) -> Result<(BoardBinding, BoardProjection, BoardProjection), Error> {
    let (binding, (full, at_anchor)) = load_readonly_consistent(store, |s, _| {
        read_snapshot_with_anchor_once(s, anchor).map(Some)
    })?
    .ok_or_else(|| {
        Error::Config(format!(
            "board {} anchor snapshot could not be loaded",
            store.dir().display()
        ))
    })?;
    Ok((binding, full, at_anchor))
}

/// Load a board projection strictly read-only together with the exact verified `BoardBinding`
/// observed consistently across the snapshot load.
pub fn load_board_snapshot_readonly(
    store: &BoardStore,
) -> Result<(BoardBinding, BoardProjection), Error> {
    load_board_snapshot_readonly_with_policy(store, ColdReplayPolicy::Allow)?
        .ok_or_else(|| snapshot_unavailable(store))
}

fn snapshot_unavailable(store: &BoardStore) -> Error {
    Error::Config(format!(
        "board {} snapshot could not be loaded",
        store.dir().display()
    ))
}

/// Reuse a prior read only after checking the binding, rekey state and the exact segment
/// identities. Journal replays have no cache timestamp, so verify their content sums too.
pub fn load_board_snapshot_readonly_reusing(
    store: &BoardStore,
    previous: Option<&Arc<BoardReadSnapshot>>,
) -> Result<Arc<BoardReadSnapshot>, Error> {
    let (_, snapshot) = load_readonly_consistent(store, |s, binding| {
        let ws = s.workspace();
        let events = pin_board_events(ws)?;
        if let Some(known) = previous
            && known.binding == *binding
            && known.sources.whole
            && verify_sources(ws, &events, &known.sources.files, known.written).is_some()
        {
            return Ok(Some(Arc::clone(known)));
        }
        let read = read_snapshot_once(s, &events, ColdReplayPolicy::Allow)?;
        Ok(read.map(|read| {
            Arc::new(BoardReadSnapshot {
                binding: binding.clone(),
                projection: Arc::new(read.projection),
                sources: read.sources,
                written: read.written,
            })
        }))
    })?
    .ok_or_else(|| snapshot_unavailable(store))?;
    Ok(snapshot)
}

/// Load a board projection strictly read-only: uses a validated `board-projection` snapshot cache
/// when current, otherwise replays segments in memory without ever writing to disk. Verifies
/// binding epoch and absence of an active committed `.rekey-<replica>` around snapshot acquisition
/// with bounded, cancellable backoff so live rekeys or concurrent segment unlinks settle cleanly
/// without exposing duplicate half-promoted state.
pub fn load_board_projection_readonly(store: &BoardStore) -> Result<BoardProjection, Error> {
    load_board_snapshot_readonly(store).map(|(_, projection)| projection)
}
