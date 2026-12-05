//! The operating-system lock and the cache phase it protects have one lifetime.

use super::Workspace;
use crate::fs::LockedFile;
use crate::{Error, layout, private_dir, private_dirs};

/// An exclusive store lock. Dropping it invalidates the phase's cached identities before
/// releasing the file lock, including when a caller unwinds.
#[derive(Debug)]
#[must_use = "dropping the guard releases the store lock"]
pub struct WorkspaceLock<'a> {
    workspace: &'a Workspace,
    _file: LockedFile,
}

impl WorkspaceLock<'_> {
    /// The workspace whose lock this guard holds.
    pub fn workspace(&self) -> &Workspace {
        self.workspace
    }
}

impl Workspace {
    /// Locks this store and begins a fresh cache phase. The guard must outlive all work in that
    /// phase. A second call on this handle returns `IO` while its guard is live. A separate handle
    /// for the same store waits on the file lock.
    /// Bind the returned guard: discarding it immediately releases the lock and warns.
    ///
    /// ```compile_fail
    /// #![deny(unused_must_use)]
    /// # fn discarded(ws: &beadroll_store::Workspace) -> Result<(), beadroll_store::Error> {
    /// ws.lock()?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn lock(&self) -> Result<WorkspaceLock<'_>, Error> {
        let lock_path = self.dir.join(layout::LOCK);
        if self.is_guarded() {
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
}

impl Drop for WorkspaceLock<'_> {
    fn drop(&mut self) {
        // Invalidated before `self._file` (`LockedFile`) drops and unlocks the descriptor.
        self.workspace.leave_guarded_lock();
    }
}

#[cfg(test)]
mod tests;
