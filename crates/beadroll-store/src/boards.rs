mod actor;
mod append;
mod binding;
mod cursors;
mod dir_io;
mod hash;
mod io;
mod leave;
mod meta;
mod preflight;
mod projection;
mod reattach;
mod registry;
mod rekey;
mod staging;
mod sweep;

use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use beadroll_git::{Cancel, Deadline};

pub use actor::{
    BoardActorOptions, BoardIdentity, BoardIdentityMode, HarnessLookup, HarnessProbe,
    TerminalPresence, derive_board_actor, slugify_board_handle,
};
pub use append::append_board_events_locked;
pub use binding::{BoardBinding, validate_board_ssh_command};
pub use cursors::{
    SESSION_CURSOR_MAX_AGE_MS, commit_board_inbox_delivery_locked,
    commit_board_inbox_delivery_with_caps_locked, cursor_file_name, cursors_dir,
    load_board_cursor_locked, load_board_cursor_readonly, prune_stale_session_cursors_locked,
    save_board_cursor_locked,
};
pub use hash::{git_blob_oid, git_blob_oid_of_path};
pub use leave::{
    ForceMode, ForgetTarget, LeaveOutcome, RetainedStore, forget_board, leave_alias,
    list_retained_stores,
};
pub use meta::{BoardMeta, PublishedPin, PublishedState, SegmentDigest, UncertainPush};
pub use preflight::inspect_recovery_artifacts;
pub use projection::{
    BoardLockStatus, ColdReplayPolicy, LoadedBoardProjection, board_lock_status,
    board_projection_path, board_segment_files, is_board_last_sync_fresh, is_board_pull_fresh,
    load_board_projection_locked, load_board_projection_locked_into,
    load_board_projection_locked_report, load_board_projection_locked_with_journal,
    load_board_projection_readonly, load_board_snapshot_readonly,
    load_board_snapshot_readonly_with_policy, load_board_snapshot_with_anchor_readonly,
    read_board_replica_segments_with_repair_nofollow,
    read_board_replica_segments_with_repair_nofollow_into,
    read_board_segments_with_repair_nofollow, read_board_segments_with_repair_nofollow_into,
    record_hook_pull_attempt,
};
pub use reattach::{ReattachOutcome, ReattachRebind, ReattachRequest, reattach_retained_store};
pub use registry::{
    AliasChoice, BoardRegistry, BoardRegistryLock, RegistryEntry, SetDefault,
    default_alias_for_remote, parse_store_dir_name,
};
pub use rekey::{
    RekeyClearUncertain, RekeyRecoveryReport, RekeyStageSpec, StagedQuarantineFile,
    bounded_board_archive_base, has_pending_rekey_in_dir, recover_rekey_locked,
    rekey_cleanup_dir_name, rekey_stage_dir_name, stage_rekey_locked,
};
pub use staging::{InstallOutcome, InstallRequest, StagedBoardDir};

use crate::error::Error;
use crate::fs::{LockCreate, LockIdentity, LockedFile};
use crate::layout;
use crate::settings::Settings;
use crate::workspace::{LockState, Workspace, WorkspaceLock};

pub fn boards_root(settings: &Settings) -> Result<PathBuf, Error> {
    Ok(settings.home()?.join(layout::BOARDS))
}

#[derive(Debug)]
pub struct BoardStore {
    dir_name: String,
    expected_generation: String,
    binding: BoardBinding,
    workspace: Workspace,
    transport_holding: Cell<LockState>,
}

#[derive(Debug)]
#[must_use = "dropping BoardTransportLock releases transport.lock"]
pub struct BoardTransportLock<'a> {
    store: &'a BoardStore,
    binding: BoardBinding,
    _file: LockedFile,
}

#[derive(Debug)]
#[must_use = "dropping BoardWsLock releases ws.lock"]
pub struct BoardWsLock<'a> {
    store: &'a BoardStore,
    binding: BoardBinding,
    ws_lock: WorkspaceLock<'a>,
}

impl Drop for BoardTransportLock<'_> {
    fn drop(&mut self) {
        self.store.transport_holding.set(LockState::Unlocked);
    }
}

impl BoardTransportLock<'_> {
    pub fn store(&self) -> &BoardStore {
        self.store
    }

    pub fn binding(&self) -> &BoardBinding {
        &self.binding
    }

    pub fn is_publication_dirty(&self) -> Result<bool, Error> {
        io::regular_file_exists(self.store.dir(), layout::BOARD_PUBLICATION_DIRTY)
    }

    pub fn flush_publication_dirty_dir(&self) -> Result<(), Error> {
        io::flush_existing_dir(
            self.store.dir(),
            layout::BOARD_PUBLICATION_DIRTY,
            &self.store.workspace().settings.failpoints,
        )
    }

    pub fn mark_publication_dirty(&self) -> Result<(), Error> {
        io::write_existing_atomic(
            self.store.dir(),
            layout::BOARD_PUBLICATION_DIRTY,
            b"",
            64,
            &self.store.workspace().settings.failpoints,
        )
    }

    pub fn clear_publication_dirty(&self) -> Result<(), Error> {
        io::remove_existing_atomic(
            self.store.dir(),
            layout::BOARD_PUBLICATION_DIRTY,
            &self.store.workspace().settings.failpoints,
        )
    }
}

impl<'a> BoardWsLock<'a> {
    pub fn store(&self) -> &BoardStore {
        self.store
    }

    pub fn workspace(&self) -> &Workspace {
        self.ws_lock.workspace()
    }

    pub fn binding(&self) -> &BoardBinding {
        &self.binding
    }

    fn prepare_binding_replacement(
        &self,
        transport: &BoardTransportLock<'_>,
        next: &BoardBinding,
    ) -> Result<io::PreparedBoardFile, Error> {
        if !std::ptr::eq(transport.store, self.store) {
            return Err(Error::Config(
                "board transport lock does not belong to this board store".to_owned(),
            ));
        }
        if !self.binding.same_immutable_identity(next) {
            return Err(Error::Config(
                "cannot change immutable board binding identity fields in place".to_owned(),
            ));
        }
        if next.binding_epoch <= self.binding.binding_epoch {
            return Err(Error::Config(
                "board binding_epoch must strictly increase on binding replacement".to_owned(),
            ));
        }
        next.prepare_existing(self.store.dir(), &self.store.workspace.settings.failpoints)
    }

    fn commit_binding_replacement(
        &mut self,
        transport: &mut BoardTransportLock<'_>,
        prepared: io::PreparedBoardFile,
        next: BoardBinding,
    ) -> Result<(), Error> {
        let failpoints = &self.store.workspace.settings.failpoints;
        let committed = prepared.commit_rename(failpoints)?;
        // Update both guard snapshots immediately once rename succeeds, before parent dir flush.
        transport.binding = next.clone();
        self.binding = next;
        committed.flush(failpoints)
    }

    pub fn replace_binding(
        &mut self,
        transport: &mut BoardTransportLock<'_>,
        next: BoardBinding,
    ) -> Result<(), Error> {
        let prepared = self.prepare_binding_replacement(transport, &next)?;
        self.commit_binding_replacement(transport, prepared, next)
    }

    pub fn commit_rebind(
        &mut self,
        transport: &mut BoardTransportLock<'_>,
        next: BoardBinding,
        meta: &BoardMeta,
        force: ForceMode,
    ) -> Result<(), Error> {
        if let Some(ref ps) = meta.published_state
            && !ps.matches_binding(&next)
        {
            return Err(Error::Config(
                "rebind published_state pin does not match target board binding".to_owned(),
            ));
        }
        let uncertain = self.store.dir().join(layout::BOARD_UNCERTAIN_PUSH);
        let has_uncertain = match std::fs::symlink_metadata(&uncertain) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => false,
            Err(err) => return Err(beadroll_git::IoError::at(&err, &uncertain).into()),
            Ok(st) if !st.file_type().is_file() => {
                return Err(beadroll_git::IoError::at(
                    &std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "uncertain-push.json is not a regular file",
                    ),
                    &uncertain,
                )
                .into());
            }
            Ok(_) => true,
        };
        if has_uncertain && force == ForceMode::Safe {
            return Err(Error::Config(
                "board has an unreconciled uncertain push (uncertain-push.json); run `bead board sync` or pass `--force` to rebind"
                    .to_owned(),
            ));
        }
        let failpoints = &self.store.workspace.settings.failpoints;
        let prep_meta = meta.prepare_existing(self.store.dir(), failpoints)?;
        let prep_binding = self.prepare_binding_replacement(transport, &next)?;
        let committed_meta = prep_meta.commit_rename(failpoints)?;
        committed_meta.flush(failpoints)?;
        if has_uncertain && force == ForceMode::Force {
            self.clear_uncertain_push()?;
        }
        self.commit_binding_replacement(transport, prep_binding, next)
    }

    pub fn write_meta(&self, meta: &BoardMeta) -> Result<(), Error> {
        meta.write_existing(self.store.dir(), &self.store.workspace.settings.failpoints)
    }

    pub fn write_uncertain_push(&self, push: &UncertainPush) -> Result<(), Error> {
        push.write_existing(self.store.dir(), &self.store.workspace.settings.failpoints)
    }

    pub fn clear_uncertain_push(&self) -> Result<(), Error> {
        UncertainPush::clear_existing(self.store.dir(), &self.store.workspace.settings.failpoints)
    }

    pub fn has_unpublished_local_state(&self) -> Result<bool, Error> {
        preflight::has_unpublished_local_state(self.store.dir(), &self.binding)
    }
}

impl BoardStore {
    pub fn open(
        settings: Arc<Settings>,
        dir_name: &str,
        expected_generation: &str,
    ) -> Result<Self, Error> {
        let Some((_, dir_gen)) = parse_store_dir_name(dir_name) else {
            return Err(Error::NotJoined(format!(
                "invalid board store directory {dir_name:?}"
            )));
        };
        if dir_gen != expected_generation {
            return Err(Error::NotJoined(format!(
                "board store generation mismatch for {dir_name:?}"
            )));
        }
        let root = boards_root(&settings)?;
        match std::fs::symlink_metadata(&root) {
            Ok(meta) if meta.file_type().is_dir() => {}
            Ok(_) => {
                return Err(Error::io_message(format!(
                    "boards directory path is not a directory: {}",
                    root.display()
                )));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(Error::NotJoined(format!(
                    "boards directory does not exist: {}",
                    root.display()
                )));
            }
            Err(error) => return Err(beadroll_git::IoError::at(&error, &root).into()),
        }
        let store_dir = root.join(dir_name);
        match std::fs::symlink_metadata(&store_dir) {
            Ok(meta) if meta.file_type().is_dir() => {}
            Ok(_) => {
                return Err(Error::io_message(format!(
                    "board store path is not a directory: {}",
                    store_dir.display()
                )));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(Error::NotJoined(format!(
                    "board store does not exist: {}",
                    store_dir.display()
                )));
            }
            Err(error) => return Err(beadroll_git::IoError::at(&error, &store_dir).into()),
        }
        let binding = load_verified_binding(&store_dir, dir_name, expected_generation)?;
        let workspace = Workspace::open_board(settings, &binding.workspace, store_dir)?;
        Ok(Self {
            dir_name: dir_name.to_owned(),
            expected_generation: expected_generation.to_owned(),
            binding,
            workspace,
            transport_holding: Cell::new(LockState::Unlocked),
        })
    }

    pub fn open_alias(settings: Arc<Settings>, alias: &str) -> Result<Self, Error> {
        let registry = BoardRegistry::read_and_cleanup(&settings)?;
        let Some(entry) = registry.boards.get(alias) else {
            return Err(Error::NotJoined(format!(
                "board alias {alias:?} is not joined"
            )));
        };
        Self::open(settings, &entry.dir, &entry.generation)
    }

    pub fn dir_name(&self) -> &str {
        &self.dir_name
    }

    pub fn dir(&self) -> &Path {
        &self.workspace.dir
    }

    pub fn sync_git_dir(&self) -> PathBuf {
        self.workspace.dir.join(layout::SYNC_GIT)
    }

    pub fn initial_binding(&self) -> &BoardBinding {
        &self.binding
    }

    pub fn workspace(&self) -> &Workspace {
        &self.workspace
    }

    pub fn has_pending_rekey(&self) -> Result<bool, Error> {
        has_pending_rekey_in_dir(self.dir())
    }

    pub fn read_verified_binding(&self) -> Result<BoardBinding, Error> {
        load_verified_binding(
            &self.workspace.dir,
            &self.dir_name,
            &self.expected_generation,
        )
    }

    pub fn lock_transport(
        &self,
        deadline: Deadline,
        cancel: Option<&Cancel>,
    ) -> Result<BoardTransportLock<'_>, Error> {
        let lock_path = self.workspace.dir.join(layout::BOARD_TRANSPORT_LOCK);
        if self.transport_holding.get() == LockState::Locked {
            return Err(Error::io_message(format!(
                "board transport lock is already held by this store handle: {}",
                lock_path.display()
            )));
        }
        if self.workspace.holding() {
            return Err(Error::io_message(format!(
                "board transport lock cannot be acquired while ws.lock is held: {}",
                lock_path.display()
            )));
        }
        let file =
            match LockedFile::open_until(&lock_path, LockCreate::ExistingOnly, deadline, cancel) {
                Ok(file) => file,
                Err(Error::Io(io)) if io.errno == Some(rustix::io::Errno::NOENT.raw_os_error()) => {
                    return Err(Error::NotJoined(format!(
                        "board transport lock is gone: {}",
                        lock_path.display()
                    )));
                }
                Err(error) => return Err(error),
            };
        if file.verify_path(&lock_path)? == LockIdentity::UnlinkedOrReplaced {
            return Err(Error::NotJoined(format!(
                "board transport lock was unlinked or replaced: {}",
                lock_path.display()
            )));
        }
        let binding = load_verified_binding(
            &self.workspace.dir,
            &self.dir_name,
            &self.expected_generation,
        )?;
        self.transport_holding.set(LockState::Locked);
        Ok(BoardTransportLock {
            store: self,
            binding,
            _file: file,
        })
    }

    pub(super) fn lock_ws_raw(
        &self,
        deadline: Deadline,
        cancel: Option<&Cancel>,
    ) -> Result<BoardWsLock<'_>, Error> {
        let ws_lock = self.workspace.lock_board_existing(deadline, cancel)?;
        let binding = load_verified_binding(
            &self.workspace.dir,
            &self.dir_name,
            &self.expected_generation,
        )?;
        Ok(BoardWsLock {
            store: self,
            binding,
            ws_lock,
        })
    }

    pub fn lock_ws(
        &self,
        deadline: Deadline,
        cancel: Option<&Cancel>,
    ) -> Result<BoardWsLock<'_>, Error> {
        let lock = self.lock_ws_raw(deadline, cancel)?;
        let _ = recover_rekey_locked(&lock)?;
        Ok(lock)
    }
}

fn load_verified_binding(
    store_dir: &Path,
    dir_name: &str,
    expected_generation: &str,
) -> Result<BoardBinding, Error> {
    let Some(binding) = BoardBinding::read(store_dir)? else {
        return Err(Error::NotJoined(format!(
            "board binding is missing: {}",
            store_dir.display()
        )));
    };
    if binding.generation != expected_generation || binding.dir_name() != dir_name {
        return Err(Error::NotJoined(format!(
            "board binding generation changed: {}",
            store_dir.display()
        )));
    }
    Ok(binding)
}

#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_actor;
#[cfg(test)]
mod tests_cursors;
#[cfg(test)]
mod tests_leave;
#[cfg(test)]
mod tests_projection;
#[cfg(test)]
mod tests_reattach;
#[cfg(test)]
mod tests_rekey;
#[cfg(test)]
mod tests_rekey_durability;
#[cfg(test)]
mod tests_rekey_hardening;
#[cfg(test)]
mod tests_rekey_install;
