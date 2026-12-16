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
        let file =
            match LockedFile::open_until(&lock_path, LockCreate::ExistingOnly, deadline, cancel) {
                Ok(file) => file,
                Err(Error::Io(io)) if io.errno == Some(libc_enoent()) => {
                    return Err(Error::NotJoined(format!(
                        "board store lock is gone: {}",
                        lock_path.display()
                    )));
                }
                Err(error) => return Err(error),
            };
        if file.verify_path(&lock_path)? == LockIdentity::UnlinkedOrReplaced {
            return Err(Error::NotJoined(format!(
                "board store lock was unlinked or replaced: {}",
                lock_path.display()
            )));
        }
        self.enter_guarded_lock();
        Ok(WorkspaceLock {
            workspace: self,
            _file: file,
        })
    }
}

fn libc_enoent() -> i32 {
    rustix::io::Errno::NOENT.raw_os_error()
}

impl Drop for WorkspaceLock<'_> {
    fn drop(&mut self) {
        // Invalidate the cache phase before `_file` drops and unlocks the store.
        self.workspace.leave_guarded_lock();
    }
}

#[cfg(test)]
mod tests;
