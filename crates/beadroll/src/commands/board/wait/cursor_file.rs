use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use beadroll_core::board::BoardCaller;
use beadroll_core::board::watch::{
    BoardKey, BoardWatchState, MAX_WAIT_CURSOR_BYTES, RetractionFrontier, WAIT_CURSOR_VERSION,
    WaitCursorFile, WaitFilter, WatchAdvance, WatchCursorError, WatchEvent, WatchedThreadState,
    apply_owned_active_sync_monotonic, apply_watch_advances_monotonic, decode_wait_cursor_file,
    encode_wait_cursor_file,
};
use beadroll_core::code::Code;
use beadroll_core::id::{EventId, ReplicaId};
use beadroll_git::{Deadline, Env};
use beadroll_store::{
    BoardIdentityMode, BoardReadSnapshot, BoardStore, LockedCursorFile, PinnedCursorDir, Settings,
    load_board_snapshot_readonly_reusing,
};

use crate::commands::Failure;
use crate::commands::board::{BoardContext, derive_identity_with_deadline};

impl From<WatchCursorError> for Failure {
    fn from(error: WatchCursorError) -> Self {
        match error {
            WatchCursorError::Invalid(message) => Self::new(Code::Config, message),
            WatchCursorError::CallerMismatch { .. } => {
                Self::new(Code::Validation, format!("--cursor-file {error}"))
            }
            WatchCursorError::Write(err) => err.into(),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum PerBoardFallback {
    Allow,
    Deny,
}

/// Derive a board-independent caller principal for `--cursor-file` header binding so per-board
/// handles, skipped boards, or joining/leaving boards never break multi-board cursor files while
/// each board entry still validates its exact per-board `caller_key`.
pub(super) fn compute_caller_binding(
    ctx: &BoardContext,
    as_handle: Option<&std::ffi::OsStr>,
    machine_handle: Option<&str>,
    fallback: PerBoardFallback,
    overall_deadline: Deadline,
) -> Result<String, Failure> {
    match derive_identity_with_deadline(
        ctx,
        None,
        machine_handle,
        ReplicaId::from_u32(0),
        as_handle,
        BoardIdentityMode::Read,
        overall_deadline,
    ) {
        Ok(identity) => Ok(identity.caller.key().to_owned()),
        Err(err)
            if err.code == Code::Config
                && fallback == PerBoardFallback::Allow
                && as_handle.is_none()
                && machine_handle.is_none()
                && ctx.actor_flag.is_none() =>
        {
            Ok("human:per-board".to_owned())
        }
        Err(err) => Err(err),
    }
}

const CURSOR_LOCK_TIMEOUT: Duration = Duration::from_secs(5);

pub(super) struct CursorFileHandle {
    dir: PinnedCursorDir,
}

pub(super) struct BoundCursorFile {
    dir: PinnedCursorDir,
    caller_binding: String,
    filter: WaitFilter,
    detached: Arc<Settings>,
    deadline: Deadline,
}

type SavedCursor = (WaitCursorFile, Vec<u8>);

#[derive(Default)]
pub(super) struct DeliveryCache {
    cursor: Option<SavedCursor>,
    boards: BTreeMap<BoardKey, PendingReads>,
}

#[derive(Default)]
struct PendingReads {
    remaining: usize,
    snapshot: Option<Arc<BoardReadSnapshot>>,
}

impl DeliveryCache {
    pub(super) fn for_events(events: &[WatchEvent]) -> Self {
        let mut cache = Self::default();
        for event in events {
            cache
                .boards
                .entry(event.board_key.clone())
                .or_default()
                .remaining += 1;
        }
        cache
    }
}

pub(super) struct BoardAdvanceCommit {
    pub(super) snapshot: Option<Arc<BoardReadSnapshot>>,
    pub(super) board_key: BoardKey,
    pub(super) store_dir: String,
    pub(super) caller: BoardCaller,
    pub(super) updates: BoardUpdates,
}

#[derive(Default)]
pub(super) struct BoardUpdates {
    pub(super) advances: Vec<WatchAdvance>,
    pub(super) silent_tracks: Vec<(EventId, WatchedThreadState)>,
    pub(super) owned_active_sync: Vec<(EventId, Vec<RetractionFrontier>)>,
    pub(super) silent_advances: Vec<WatchAdvance>,
}

impl BoardUpdates {
    pub(super) fn track_missing_threads(&self, state: &mut BoardWatchState) {
        for (tid, thread) in &self.silent_tracks {
            state
                .watched_threads
                .entry(*tid)
                .or_insert_with(|| thread.clone());
        }
    }
}

impl CursorFileHandle {
    pub(super) fn resolve(
        raw_path: &Path,
        caller_cwd: &Path,
        detached: &Settings,
    ) -> Result<Self, Failure> {
        let dir = PinnedCursorDir::resolve(raw_path, caller_cwd, detached.home()?)?;
        Ok(Self { dir })
    }

    pub(super) fn bind(
        self,
        caller_binding: String,
        filter: &WaitFilter,
        detached: Arc<Settings>,
        deadline: Deadline,
    ) -> BoundCursorFile {
        BoundCursorFile {
            dir: self.dir,
            caller_binding,
            filter: filter.clone(),
            detached,
            deadline,
        }
    }
}

impl BoundCursorFile {
    fn lock_and_read(
        &self,
        cached: Option<SavedCursor>,
    ) -> Result<(LockedCursorFile<'_>, Option<WaitCursorFile>), Failure> {
        let lock_deadline = Deadline::after(CURSOR_LOCK_TIMEOUT).min(self.deadline);
        let cancel = self.detached.git.cancellation().map(Arc::as_ref);
        let (guard, bytes) =
            self.dir
                .lock_and_read(lock_deadline, cancel, MAX_WAIT_CURSOR_BYTES)?;
        let Some(bytes) = bytes else {
            return Ok((guard, None));
        };
        let file = match cached {
            Some((file, saved)) if saved == bytes => file,
            _ => self.decode_validated(&bytes)?,
        };
        Ok((guard, Some(file)))
    }

    pub(super) fn load(&self) -> Result<Option<WaitCursorFile>, Failure> {
        Ok(self.lock_and_read(None)?.1)
    }

    fn load_or_create_locked(
        &self,
        cached: Option<SavedCursor>,
    ) -> Result<(LockedCursorFile<'_>, WaitCursorFile), Failure> {
        let (guard, file) = self.lock_and_read(cached)?;
        let file = file.unwrap_or_else(|| WaitCursorFile {
            version: WAIT_CURSOR_VERSION,
            caller_binding: self.caller_binding.clone(),
            filter: self.filter.clone(),
            boards: BTreeMap::new(),
        });
        Ok((guard, file))
    }

    /// Persist initial seeded baselines for any tracked boards absent from the cursor file so
    /// quiet or interrupted runs never lose their starting frontier on restart.
    pub(super) fn persist_missing_baselines<'a>(
        &self,
        seeds: impl ExactSizeIterator<Item = &'a BoardWatchState>,
    ) -> Result<(), Failure> {
        if seeds.len() == 0 {
            return Ok(());
        }
        let (guard, mut file) = self.load_or_create_locked(None)?;
        let mut changed = false;
        for seed in seeds {
            match file.boards.entry(seed.key.clone()) {
                std::collections::btree_map::Entry::Vacant(slot) => {
                    slot.insert(seed.clone());
                    changed = true;
                }
                std::collections::btree_map::Entry::Occupied(slot) => {
                    slot.get().validate_caller(&seed.caller_key)?;
                }
            }
        }
        if !changed {
            return Ok(());
        }
        let (_, bytes) = encode_wait_cursor_file(file)?;
        guard.write_atomic(&bytes, &self.detached.failpoints, None)?;
        Ok(())
    }

    pub(super) fn persist_advances(
        &self,
        now_ms: u64,
        commits: &[BoardAdvanceCommit],
        batch_limits: Option<&Env>,
        cache: &mut DeliveryCache,
    ) -> Result<(), Failure> {
        if commits.is_empty() {
            return Ok(());
        }
        self.detached.failpoints.hit("wait.cursor.before-persist");
        let (guard, mut file) = self.load_or_create_locked(cache.cursor.take())?;

        for commit in commits {
            let mut settings = (*self.detached).clone();
            settings.git = self.detached.git.tighten_limits(self.deadline, None);
            let store = BoardStore::open(
                Arc::new(settings),
                &commit.store_dir,
                &commit.board_key.generation,
            )?;
            let pending = cache.boards.get_mut(&commit.board_key);
            let previous = pending
                .as_ref()
                .and_then(|pending| pending.snapshot.as_ref())
                .or(commit.snapshot.as_ref());
            let read = load_board_snapshot_readonly_reusing(&store, previous)?;
            let binding = read.binding();
            let fresh_proj = read.projection();
            if binding.store_id != commit.board_key.store_id
                || binding.generation != commit.board_key.generation
            {
                return Err(Failure::new(
                    Code::NotJoined,
                    format!(
                        "board store {} generation changed before cursor commit",
                        commit.store_dir
                    ),
                ));
            }

            let entry = match file.boards.entry(commit.board_key.clone()) {
                std::collections::btree_map::Entry::Vacant(slot) => slot.insert(BoardWatchState {
                    key: commit.board_key.clone(),
                    caller_key: commit.caller.key().to_owned(),
                    cursor: beadroll_core::board::BoardCursor::empty(&commit.caller, now_ms),
                    watched_threads: BTreeMap::new(),
                }),
                std::collections::btree_map::Entry::Occupied(slot) => {
                    let existing = slot.into_mut();
                    existing.validate_caller(commit.caller.key())?;
                    existing
                }
            };

            commit.updates.track_missing_threads(entry);
            for (tid, owned_msgs) in &commit.updates.owned_active_sync {
                apply_owned_active_sync_monotonic(entry, fresh_proj, *tid, owned_msgs);
            }
            apply_watch_advances_monotonic(
                entry,
                fresh_proj,
                &commit.caller,
                &commit.updates.silent_advances,
                now_ms,
            );
            apply_watch_advances_monotonic(
                entry,
                fresh_proj,
                &commit.caller,
                &commit.updates.advances,
                now_ms,
            );
            if let Some(pending) = pending {
                pending.remaining = pending.remaining.saturating_sub(1);
                pending.snapshot = (pending.remaining > 0).then_some(read);
            }
        }

        let (file, bytes) = encode_wait_cursor_file(file)?;
        guard.write_atomic(&bytes, &self.detached.failpoints, batch_limits)?;
        cache.cursor = Some((file, bytes));
        Ok(())
    }

    fn decode_validated(&self, bytes: &[u8]) -> Result<WaitCursorFile, Failure> {
        let display = self.dir.display_path();
        let file = decode_wait_cursor_file(bytes).map_err(|error| {
            let mut err = Failure::from(error);
            err.message = format!("{}: {}", display.display(), err.message);
            err
        })?;
        if file.caller_binding != self.caller_binding {
            return Err(Failure::new(
                Code::Validation,
                format!(
                    "--cursor-file {} is bound to caller {:?}, not {:?}",
                    display.display(),
                    file.caller_binding,
                    self.caller_binding
                ),
            ));
        }
        if file.filter != self.filter {
            return Err(Failure::new(
                Code::Validation,
                format!(
                    "--cursor-file {} is bound to filter {:?}, not {:?}",
                    display.display(),
                    file.filter.describe(),
                    self.filter.describe()
                ),
            ));
        }
        Ok(file)
    }
}
