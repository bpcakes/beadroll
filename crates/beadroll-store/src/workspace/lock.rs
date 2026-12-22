use std::path::Path;

use beadroll_git::{Cancel, Deadline};

use super::{Workspace, WorkspaceKind};
use crate::fs::{LockCreate, LockIdentity, LockedFile};
use crate::{Error, layout, private_dir, private_dirs};

#[derive(Debug)]
#[must_use = "dropping the guard releases the store lock"]
pub struct WorkspaceLock<'a> {
    workspace: &'a Workspace,
    _file: LockedFile,
}

impl WorkspaceLock<'_> {
    pub fn workspace(&self) -> &Workspace {
        self.workspace
    }
}

impl Workspace {
    /// ```compile_fail
    /// #![deny(unused_must_use)]
    /// # fn discarded(ws: &beadroll_store::Workspace) -> Result<(), beadroll_store::Error> {
    /// ws.lock()?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn lock(&self) -> Result<WorkspaceLock<'_>, Error> {
        let lock_path = self.dir.join(layout::LOCK);
        if self.kind == WorkspaceKind::Board {
            return Err(Error::io_message(format!(
                "board store lock must be opened non-creating via BoardStore::lock_ws: {}",
                lock_path.display()
            )));
        }
        if self.holding() {
            return Err(Error::io_message(format!(
                "store lock is already held by this workspace handle: {}",
                lock_path.display()
            )));
        }
        let failpoints = &self.settings.failpoints;
        private_dir(&self.settings.home()?, failpoints)?;
        private_dir(&self.dir, failpoints)?;
        private_dirs(&self.events_dir, failpoints)?;
        let file = LockedFile::open_waiting(&lock_path, || {
            failpoints.hit("lock.wait");
        })?;
        self.enter_guarded_lock();
        Ok(WorkspaceLock {
            workspace: self,
            _file: file,
        })
    }

    pub(crate) fn lock_board_existing(
        &self,
        deadline: Deadline,
        cancel: Option<&Cancel>,
    ) -> Result<WorkspaceLock<'_>, Error> {
        let lock_path = self.dir.join(layout::LOCK);
        if self.kind != WorkspaceKind::Board {
            return Err(Error::io_message(format!(
                "non-creating board lock requires a board workspace: {}",
                lock_path.display()
            )));
        }
        if self.holding() {
            return Err(Error::io_message(format!(
                "store lock is already held by this workspace handle: {}",
                lock_path.display()
            )));
        }
        let file = Self::open_board_lock(&lock_path, "board store lock", deadline, cancel)?;
        self.enter_guarded_lock();
        Ok(WorkspaceLock {
            workspace: self,
            _file: file,
        })
    }

    pub(crate) fn open_board_lock(
        path: &Path,
        label: &str,
        deadline: Deadline,
        cancel: Option<&Cancel>,
    ) -> Result<LockedFile, Error> {
        let file = match LockedFile::open_until(path, LockCreate::ExistingOnly, deadline, cancel) {
            Err(Error::Io(io)) if io.errno == Some(rustix::io::Errno::NOENT.raw_os_error()) => {
                return Err(Error::NotJoined(format!(
                    "{label} is gone: {}",
                    path.display()
                )));
            }
            result => result?,
        };
        if file.verify_path(path)? == LockIdentity::UnlinkedOrReplaced {
            return Err(Error::NotJoined(format!(
                "{label} was unlinked or replaced: {}",
                path.display()
            )));
        }
        Ok(file)
    }
}

impl Drop for WorkspaceLock<'_> {
    fn drop(&mut self) {
        // Invalidate the cache phase before `_file` drops and unlocks the store.
        self.workspace.leave_guarded_lock();
    }
}

#[cfg(test)]
mod tests;
