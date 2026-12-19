use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use beadroll_core::board::is_valid_board_workspace;
use beadroll_core::configuration::Configuration;
use beadroll_core::text::repr_str;

use super::{CommandState, LockState, Workspace, WorkspaceKind};
use crate::error::Error;
use crate::fs::entry_type;
use crate::journal::{AttemptReads, paths::UnrelatedFiles};
use crate::layout;
use crate::listing::Claims;
use crate::settings::Settings;

impl Workspace {
    pub fn open_board(
        settings: Arc<Settings>,
        workspace_id: &str,
        store_dir: PathBuf,
    ) -> Result<Workspace, Error> {
        if !is_valid_board_workspace(workspace_id) {
            return Err(Error::Config(format!(
                "invalid board workspace id: {}",
                repr_str(workspace_id)
            )));
        }
        Self::check_board_directory(&store_dir, "board store")?;
        Ok(Workspace {
            id: workspace_id.to_owned(),
            name: None,
            origin: None,
            origin_push: false,
            config: Configuration::default(),
            derived: None,
            events_dir: store_dir.join(layout::EVENTS),
            dir: store_dir,
            settings,
            kind: WorkspaceKind::Board,
            attempt_reads: AttemptReads::Lenient,
            holding: Cell::new(LockState::Unlocked),
            command: Cell::new(CommandState::NEW),
            claims: RefCell::new(Claims::default()),
            unrelated_segments: RefCell::new(UnrelatedFiles::default()),
            meta_read: RefCell::new(None),
        })
    }

    pub(crate) fn check_board_directory(path: &Path, label: &str) -> Result<(), Error> {
        match entry_type(path)? {
            Some(kind) if kind.is_dir() => Ok(()),
            Some(_) => Err(Error::io_message(format!(
                "{label} path is not a directory: {}",
                path.display()
            ))),
            None => Err(Error::NotJoined(format!(
                "{label} does not exist: {}",
                path.display()
            ))),
        }
    }

    pub(crate) fn is_board(&self) -> bool {
        self.kind == WorkspaceKind::Board
    }

    pub(crate) fn ensure_tracker(&self, operation: &str) -> Result<(), Error> {
        if self.is_board() {
            return Err(Error::io_message(format!(
                "{operation} is only valid on Format 1 tracker workspaces: {}",
                self.dir.display()
            )));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{BoardStore, boards_root};

    #[test]
    fn board_open_checks_store_paths_before_binding_and_after_workspace_id_validation() {
        let home = tempfile::tempdir().unwrap();
        let settings = Arc::new(Settings::at_home(home.path(), None));
        let root = boards_root(&settings).unwrap();
        let name = "1122334455667788-0011223344556677";
        let dir = root.join(name);
        let open_store =
            || BoardStore::open(Arc::clone(&settings), name, "0011223344556677").unwrap_err();
        let open_workspace = |id| Workspace::open_board(Arc::clone(&settings), id, dir.clone());
        assert_eq!(
            open_store(),
            Error::NotJoined(format!(
                "boards directory does not exist: {}",
                root.display()
            ))
        );
        assert!(matches!(open_workspace("bad/id"), Err(Error::Config(_))));
        std::fs::create_dir(&root).unwrap();
        let missing = Error::NotJoined(format!("board store does not exist: {}", dir.display()));
        assert_eq!(open_store(), missing);
        assert_eq!(open_workspace("board-1").unwrap_err(), missing);

        let target = home.path().join("target");
        std::fs::create_dir(&target).unwrap();
        std::os::unix::fs::symlink(&target, &dir).unwrap();
        let symlink = Error::io_message(format!(
            "board store path is not a directory: {}",
            dir.display()
        ));
        assert_eq!(open_store(), symlink);
        assert_eq!(open_workspace("board-1").unwrap_err(), symlink);
    }
}
