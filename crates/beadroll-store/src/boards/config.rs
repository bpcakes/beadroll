use std::io::Read as _;

use beadroll_git::IoError;

use super::io::{self, CommittedBoardFile, PreparedBoardFile};
use super::{
    BoardBinding, BoardMeta, BoardRegistry, BoardRegistryLock, BoardStore, BoardTransportLock,
    BoardWsLock, ForceMode, PublishedState,
};
use crate::{Error, Failpoints, layout};

#[derive(Debug, thiserror::Error)]
pub enum BoardConfigError {
    #[error(transparent)]
    Store(#[from] Error),
    #[error("{source}. {hint}")]
    WithHint { source: Error, hint: String },
    #[error("{source}. {hint}")]
    RollbackFailed { source: Error, hint: String },
}

fn next_epoch(epoch: u64) -> Result<u64, Error> {
    epoch
        .checked_add(1)
        .ok_or_else(|| Error::Config("board binding_epoch overflowed".to_owned()))
}

fn flush_registry(
    committed: CommittedBoardFile,
    failpoints: &Failpoints,
) -> Result<(), BoardConfigError> {
    committed.flush(failpoints).map_err(|source| BoardConfigError::WithHint {
        source,
        hint: "The requested SSH and registry settings are applied but registry durability is uncertain.".to_owned(),
    })
}

fn stage_previous_meta(store: &BoardStore) -> Result<Option<PreparedBoardFile>, Error> {
    let dir = store.dir();
    let fd = io::open_existing_dir_nofollow(dir)?;
    let path = dir.join(layout::META);
    let Some(file) = crate::fs::if_present(&path, io::open_pinned_regular_at(&fd, layout::META))?
    else {
        return Ok(None);
    };
    let mut bytes = Vec::new();
    file.take(io::MAX_BOARD_META_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|err| IoError::at(&err, &path))?;
    PreparedBoardFile::prepare(
        dir,
        layout::META,
        &bytes,
        io::MAX_BOARD_META_BYTES,
        &store.workspace.settings.failpoints,
    )
    .map(Some)
}

struct PreviousConfig {
    meta: Option<PreparedBoardFile>,
    binding: Option<(PreparedBoardFile, BoardBinding)>,
}

impl PreviousConfig {
    fn restore(
        self,
        ws: &mut BoardWsLock<'_>,
        transport: &mut BoardTransportLock<'_>,
        source: Error,
    ) -> BoardConfigError {
        let failpoints = &ws.store.workspace.settings.failpoints;
        let mut hint = "The registry is unchanged. ".to_owned();
        if let Some((prepared, binding)) = self.binding
            && binding.ssh_command != ws.binding().ssh_command
        {
            let epoch = binding.binding_epoch;
            if let Err(err) = ws.commit_binding_replacement(transport, prepared, binding) {
                if ws.binding().binding_epoch == epoch {
                    hint.push_str(
                        "The previous SSH setting was restored but its durability is uncertain. ",
                    );
                } else {
                    hint.push_str("The new SSH setting remains applied. ");
                }
                hint.push_str(&format!("Restoring the binding failed ({err})."));
                return BoardConfigError::RollbackFailed { source, hint };
            }
        }
        let restored = match self.meta {
            Some(meta) => meta.commit_rename(failpoints).map(|file| {
                if let Err(err) = file.flush(failpoints) {
                    hint.push_str(&format!("Metadata durability is uncertain ({err}). "));
                }
            }),
            None => io::remove_existing_atomic(ws.store.dir(), layout::META, failpoints),
        };
        match restored {
            Ok(()) => {
                hint.push_str("The previous SSH setting and publication state were restored.")
            }
            Err(err) => {
                hint.push_str(&format!("The previous SSH setting is in effect. Restoring publication state failed ({err})."));
                return BoardConfigError::RollbackFailed { source, hint };
            }
        }
        BoardConfigError::WithHint { source, hint }
    }
}

impl BoardRegistryLock {
    pub fn save_ssh_config(
        &self,
        registry: Option<&BoardRegistry>,
        ws: &mut BoardWsLock<'_>,
        transport: &mut BoardTransportLock<'_>,
        ssh_command: Option<String>,
    ) -> Result<(), BoardConfigError> {
        let store = ws.store;
        if store.dir().parent() != Some(self.boards_dir()) {
            return Err(
                Error::Config("board store does not belong to this registry".to_owned()).into(),
            );
        }
        let failpoints = &store.workspace.settings.failpoints;
        let registry = registry
            .map(|reg| self.prepare_save(reg, failpoints))
            .transpose()?;
        if ws.binding().ssh_command == ssh_command {
            if let Some(registry) = registry {
                flush_registry(registry.commit_rename(failpoints)?, failpoints)?;
            }
            return Ok(());
        }
        let mut next = ws.binding().clone();
        next.ssh_command = ssh_command;
        next.binding_epoch = next_epoch(next.binding_epoch)?;
        next.validate_serialized()?;
        let meta = BoardMeta {
            last_sync: None,
            published_state: Some(PublishedState::empty_for(&next)),
        };
        // Reserve a fresh epoch for rollback. Readers can observe the intermediate binding.
        let binding = if registry.is_some() {
            let mut rollback = ws.binding().clone();
            rollback.binding_epoch = next_epoch(next.binding_epoch)?;
            Some((
                ws.prepare_binding_replacement(transport, &rollback)?,
                rollback,
            ))
        } else {
            None
        };
        let previous = PreviousConfig {
            meta: stage_previous_meta(store)?,
            binding,
        };
        let epoch = next.binding_epoch;
        let pending = ws.begin_rebind(transport, next, &meta, ForceMode::Safe)?;
        if let Err(source) = ws.finish_rebind(transport, pending) {
            if ws.binding().binding_epoch == epoch && registry.is_none() {
                return Err(BoardConfigError::WithHint {
                    source,
                    hint: "The SSH setting was applied but its durability is uncertain.".to_owned(),
                });
            }
            return Err(previous.restore(ws, transport, source));
        }
        if let Some(registry) = registry {
            let committed = registry
                .commit_rename(failpoints)
                .map_err(|source| previous.restore(ws, transport, source))?;
            flush_registry(committed, failpoints)?;
        }
        let _ = transport.clear_publication_dirty();
        Ok(())
    }
}
