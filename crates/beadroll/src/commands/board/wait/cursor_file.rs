mod fs_guard;

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use beadroll_core::board::BoardCaller;
use beadroll_core::code::Code;
use beadroll_core::id::EventId;
use beadroll_git::{Cancel, Deadline};
use beadroll_store::{BoardStore, Failpoints, Settings, load_board_snapshot_readonly};

use super::cursor_codec::{
    BoardKey, BoardWatchState, WAIT_CURSOR_VERSION, WaitCursorFile, WaitFilter, WatchedThreadState,
    decode_wait_cursor_file, encode_wait_cursor_file,
};
use super::detect::{WatchAdvance, apply_watch_advance_monotonic};
use crate::commands::Failure;
use fs_guard::PinnedCursorDir;

const CURSOR_LOCK_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Debug)]
pub(super) struct CursorFileHandle {
    dir: Arc<PinnedCursorDir>,
}

#[derive(Clone)]
pub(super) struct BoardAdvanceCommit {
    pub(super) board_key: BoardKey,
    pub(super) store_dir: String,
    pub(super) detached: Arc<Settings>,
    pub(super) caller: BoardCaller,
    pub(super) advances: Vec<WatchAdvance>,
    pub(super) silent_tracks: Vec<(EventId, WatchedThreadState)>,
    pub(super) owned_active_sync: Vec<(EventId, Vec<EventId>)>,
    pub(super) fallback_seed: Option<BoardWatchState>,
}

pub(super) struct CursorPersistCtx<'a> {
    pub(super) expected_caller: &'a str,
    pub(super) expected_filter: &'a WaitFilter,
    pub(super) now_ms: u64,
    pub(super) deadline: Deadline,
    pub(super) cancel: Option<&'a Cancel>,
    pub(super) failpoints: &'a Failpoints,
}

impl CursorFileHandle {
    pub(super) fn resolve(
        raw_path: &Path,
        caller_cwd: &Path,
        detached: &Settings,
    ) -> Result<Self, Failure> {
        let bead_home = detached.home()?;
        let pinned = PinnedCursorDir::resolve(raw_path, caller_cwd, bead_home)?;
        Ok(Self {
            dir: Arc::new(pinned),
        })
    }

    pub(super) fn load(
        &self,
        expected_caller: &str,
        expected_filter: &WaitFilter,
        deadline: Deadline,
        cancel: Option<&Cancel>,
    ) -> Result<Option<WaitCursorFile>, Failure> {
        let lock_deadline = Deadline::after(CURSOR_LOCK_TIMEOUT).min(deadline);
        let _guard = self.dir.lock_sibling(lock_deadline, cancel)?;
        self.read_validated_locked(expected_caller, expected_filter)
    }

    /// Persist initial seeded baselines for any tracked boards absent from the cursor file so
    /// quiet or interrupted runs never lose their starting frontier on restart.
    pub(super) fn persist_missing_baselines(
        &self,
        ctx: &CursorPersistCtx<'_>,
        seeds: &[&BoardWatchState],
    ) -> Result<(), Failure> {
        if seeds.is_empty() {
            return Ok(());
        }
        let lock_deadline = Deadline::after(CURSOR_LOCK_TIMEOUT).min(ctx.deadline);
        let _guard = self.dir.lock_sibling(lock_deadline, ctx.cancel)?;
        let (mut file, existed) =
            match self.read_validated_locked(ctx.expected_caller, ctx.expected_filter)? {
                Some(existing) => (existing, true),
                None => (
                    WaitCursorFile {
                        version: WAIT_CURSOR_VERSION,
                        caller_binding: ctx.expected_caller.to_owned(),
                        filter: ctx.expected_filter.clone(),
                        boards: BTreeMap::new(),
                    },
                    false,
                ),
            };

        let mut changed = !existed;
        for seed in seeds {
            match file.boards.entry(seed.key.clone()) {
                std::collections::btree_map::Entry::Vacant(slot) => {
                    slot.insert((*seed).clone());
                    changed = true;
                }
                std::collections::btree_map::Entry::Occupied(slot) => {
                    if slot.get().caller_key != seed.caller_key {
                        return Err(Failure::new(
                            Code::Validation,
                            format!(
                                "--cursor-file board entry caller {:?} does not match {:?}",
                                slot.get().caller_key,
                                seed.caller_key
                            ),
                        ));
                    }
                }
            }
        }
        if !changed {
            return Ok(());
        }
        let bytes = encode_wait_cursor_file(&file)?;
        self.dir.write_atomic_locked(&bytes, ctx.failpoints)
    }

    pub(super) fn persist_advances(
        &self,
        ctx: &CursorPersistCtx<'_>,
        commits: &[BoardAdvanceCommit],
    ) -> Result<(), Failure> {
        if commits.is_empty() {
            return Ok(());
        }
        ctx.failpoints.hit("wait.cursor.before-persist");
        let lock_deadline = Deadline::after(CURSOR_LOCK_TIMEOUT).min(ctx.deadline);
        let _guard = self.dir.lock_sibling(lock_deadline, ctx.cancel)?;
        let mut file = match self.read_validated_locked(ctx.expected_caller, ctx.expected_filter)? {
            Some(existing) => existing,
            None => WaitCursorFile {
                version: WAIT_CURSOR_VERSION,
                caller_binding: ctx.expected_caller.to_owned(),
                filter: ctx.expected_filter.clone(),
                boards: BTreeMap::new(),
            },
        };

        for commit in commits {
            let mut settings = (*commit.detached).clone();
            settings.git = commit.detached.git.tighten_limits(ctx.deadline, None);
            let store = BoardStore::open(
                Arc::new(settings),
                &commit.store_dir,
                &commit.board_key.generation,
            )?;
            let (binding, fresh_proj) = load_board_snapshot_readonly(&store)?;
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
                std::collections::btree_map::Entry::Vacant(slot) => {
                    let seed = commit
                        .fallback_seed
                        .clone()
                        .unwrap_or_else(|| BoardWatchState {
                            key: commit.board_key.clone(),
                            caller_key: commit.caller.key().to_owned(),
                            cursor: beadroll_core::board::BoardCursor::empty(
                                &commit.caller,
                                ctx.now_ms,
                            ),
                            watched_threads: BTreeMap::new(),
                        });
                    slot.insert(seed)
                }
                std::collections::btree_map::Entry::Occupied(slot) => {
                    let existing = slot.into_mut();
                    if existing.caller_key != commit.caller.key() {
                        return Err(Failure::new(
                            Code::Validation,
                            format!(
                                "--cursor-file board entry caller {:?} does not match {:?}",
                                existing.caller_key,
                                commit.caller.key()
                            ),
                        ));
                    }
                    existing
                }
            };

            for (tid, silent_thread) in &commit.silent_tracks {
                entry
                    .watched_threads
                    .entry(*tid)
                    .or_insert_with(|| silent_thread.clone());
            }
            for (tid, owned_msgs) in &commit.owned_active_sync {
                if let Some(tc) = entry.watched_threads.get_mut(tid) {
                    for &msg_uid in owned_msgs {
                        if !tc.retracted_messages.contains(&msg_uid)
                            && fresh_proj
                                .message(msg_uid)
                                .is_some_and(|msg| !msg.is_retracted())
                        {
                            tc.known_active_messages.insert(msg_uid);
                        }
                    }
                }
            }
            for advance in &commit.advances {
                apply_watch_advance_monotonic(
                    entry,
                    &fresh_proj,
                    &commit.caller,
                    advance,
                    ctx.now_ms,
                );
            }
        }

        let bytes = encode_wait_cursor_file(&file)?;
        self.dir.write_atomic_locked(&bytes, ctx.failpoints)
    }

    fn read_validated_locked(
        &self,
        expected_caller: &str,
        expected_filter: &WaitFilter,
    ) -> Result<Option<WaitCursorFile>, Failure> {
        let Some(bytes) = self.dir.read_locked()? else {
            return Ok(None);
        };
        let display = self.dir.display_path();
        let file = decode_wait_cursor_file(&bytes).map_err(|mut err| {
            err.message = format!("{}: {}", display.display(), err.message);
            err
        })?;
        if file.caller_binding != expected_caller {
            return Err(Failure::new(
                Code::Validation,
                format!(
                    "--cursor-file {} is bound to caller {:?}, not {:?}",
                    display.display(),
                    file.caller_binding,
                    expected_caller
                ),
            ));
        }
        if file.filter != *expected_filter {
            return Err(Failure::new(
                Code::Validation,
                format!(
                    "--cursor-file {} is bound to filter {:?}, not {:?}",
                    display.display(),
                    file.filter.describe(),
                    expected_filter.describe()
                ),
            ));
        }
        Ok(Some(file))
    }
}
