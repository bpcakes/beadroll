use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::sync::Arc;

use beadroll_core::board::is_valid_board_workspace;
use beadroll_core::configuration::Configuration;
use beadroll_core::text::repr_str;

use super::{CommandState, LockState, Workspace, WorkspaceKind};
use crate::error::Error;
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
