use std::io::Read as _;
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};

use beadroll_core::board::journal::{ForeignHistory, ForeignPast};
use beadroll_core::id::ReplicaId;
use beadroll_git::IoError;

use super::{
    Error, PinnedBoardEvents, Workspace, open_existing_subdir_at, open_pinned_regular_at,
    open_verified_subdir_at,
};

fn load(dir: &OwnedFd, path: &Path, file: &str, data: &mut Vec<u8>) -> Result<(), Error> {
    data.clear();
    open_pinned_regular_at(dir, file)
        .and_then(|mut source| source.read_to_end(data))
        .map_err(|err| IoError::at(&err, path.join(file)))?;
    Ok(())
}

impl PinnedBoardEvents {
    pub fn paths(&self) -> impl Iterator<Item = PathBuf> + '_ {
        self.replicas
            .iter()
            .flat_map(|rep| rep.files.iter().map(|name| rep.folder.join(name)))
    }

    pub fn has_replica(&self, replica: ReplicaId) -> bool {
        self.replicas.iter().any(|rep| rep.replica == replica)
    }

    pub fn has_fork_archives(&self) -> bool {
        !self.forks.is_empty()
    }

    pub fn foreign_past(&self, ws: &Workspace, own: ReplicaId) -> Result<ForeignPast, Error> {
        let mut history = ForeignHistory::new(own);
        let Some(events_fd) = self.events_fd.as_ref() else {
            return Ok(history.into_past());
        };
        let mut data = Vec::new();
        for rep in &self.replicas {
            let fd = open_verified_subdir_at(
                events_fd,
                &ws.events_dir,
                &rep.name,
                rep.dir_dev,
                rep.dir_ino,
            )?;
            for file in &rep.files {
                ws.settings.git.check()?;
                load(&fd, &rep.folder, file, &mut data)?;
                history.add_canonical(&data, rep.replica);
            }
        }
        if self.has_fork_archives() && history.has_missing_dependencies() {
            for (replica, file) in &self.forks {
                ws.settings.git.check()?;
                let Some((fd, path)) =
                    open_existing_subdir_at(events_fd, &ws.events_dir, replica.as_str())?
                else {
                    continue;
                };
                load(&fd, &path, file, &mut data)?;
                history.add_archive(&data, *replica);
            }
        }
        Ok(history.into_past())
    }
}
