mod binding;
mod hash;
mod leave;
mod meta;
mod registry;
mod staging;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use beadroll_git::{Cancel, Deadline};

pub use binding::BoardBinding;
pub use hash::git_blob_oid;
pub use leave::{
    ForceMode, ForgetTarget, LeaveOutcome, forget_board, leave_alias, list_retained_stores,
};
pub use meta::{BoardMeta, PublishedPin, PublishedState, SegmentDigest, UncertainPush};
pub use registry::{
    BoardRegistry, BoardRegistryLock, RegistryEntry, SetDefault, default_alias_for_remote,
    parse_store_dir_name,
};
pub use staging::{
    InstallOutcome, InstallRequest, ReattachRequest, StagedBoardDir, reattach_retained_store,
};

use crate::error::Error;
use crate::fs::{LockCreate, LockIdentity, LockedFile};
use crate::layout;
use crate::settings::Settings;
use crate::workspace::{Workspace, WorkspaceLock};

pub fn boards_root(settings: &Settings) -> Result<PathBuf, Error> {
    Ok(settings.home()?.join(layout::BOARDS))
}

#[derive(Debug)]
pub struct BoardStore {
    dir_name: String,
    expected_generation: String,
    binding: BoardBinding,
    workspace: Workspace,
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

impl BoardTransportLock<'_> {
    pub fn store(&self) -> &BoardStore {
        self.store
    }

    pub fn binding(&self) -> &BoardBinding {
        &self.binding
    }
}

impl<'a> BoardWsLock<'a> {
    pub fn store(&self) -> &'a BoardStore {
        self.store
    }

    pub fn workspace(&self) -> &Workspace {
        self.ws_lock.workspace()
    }

    pub fn binding(&self) -> &BoardBinding {
        &self.binding
    }

    pub fn replace_binding(&mut self, next: BoardBinding) -> Result<(), Error> {
        if next.store_id != self.binding.store_id || next.generation != self.binding.generation {
            return Err(Error::Config(
                "cannot change board store_id or generation in place".to_owned(),
            ));
        }
        if next.binding_epoch <= self.binding.binding_epoch {
            return Err(Error::Config(
                "board binding_epoch must strictly increase on binding replacement".to_owned(),
            ));
        }
        next.write(self.store.dir(), &self.store.workspace.settings.failpoints)?;
        self.binding = next;
        Ok(())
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
        let store_dir = boards_root(&settings)?.join(dir_name);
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

    pub fn lock_transport(
        &self,
        deadline: Deadline,
        cancel: Option<&Cancel>,
    ) -> Result<BoardTransportLock<'_>, Error> {
        let lock_path = self.workspace.dir.join(layout::BOARD_TRANSPORT_LOCK);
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
        Ok(BoardTransportLock {
            store: self,
            binding,
            _file: file,
        })
    }

    pub fn lock_ws(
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
