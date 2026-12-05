use super::Workspace;
use crate::fs::LockedFile;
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
        // Invalidate the cache phase before `_file` drops and unlocks the store.
        self.workspace.leave_guarded_lock();
    }
}

#[cfg(test)]
mod tests;
