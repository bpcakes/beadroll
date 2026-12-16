use std::io;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use beadroll_core::board::is_valid_board_alias;
use beadroll_git::{Cancel, Deadline, IoError};

use super::binding::BoardBinding;
use super::io::{PreparedBoardFile, validate_handle_text};
use super::leave::ForceMode;
use super::meta::{BoardMeta, PublishedState};
use super::registry::{BoardRegistryLock, RegistryEntry, SetDefault};
use super::staging::active_alias_for_board;
use super::{BoardStore, BoardTransportLock, BoardWsLock};
use crate::error::Error;
use crate::fs::{is_real_directory, reject_symlink_dir};
use crate::layout;
use crate::settings::Settings;

const REATTACH_LOCK_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug)]
pub struct ReattachRebind<'a> {
    pub remote: &'a str,
    pub endpoint: &'a str,
    pub ssh_command: Option<&'a str>,
    pub published_state: Option<PublishedState>,
    pub force_uncertain: ForceMode,
}

#[derive(Debug)]
pub struct ReattachRequest<'a> {
    pub dir_name: &'a str,
    pub expected_binding: &'a BoardBinding,
    pub rebind: Option<ReattachRebind<'a>>,
    pub alias: &'a str,
    pub alias_handle: Option<String>,
    pub set_default: SetDefault,
    pub deadline: Deadline,
    pub cancel: Option<&'a Cancel>,
}

#[derive(Debug)]
pub enum ReattachOutcome {
    Attached(Box<BoardStore>),
    StaleBinding { observed: Box<BoardBinding> },
}

struct PreparedRebind {
    meta: PreparedBoardFile,
    binding: Option<(PreparedBoardFile, BoardBinding)>,
    clear_uncertain: bool,
}

fn ensure_uncertain_push_absent(store_dir: &Path) -> Result<(), Error> {
    let uncertain = store_dir.join(layout::BOARD_UNCERTAIN_PUSH);
    match std::fs::symlink_metadata(&uncertain) {
        Ok(_) => Err(Error::Config(
            "retained board store has an unreconciled uncertain push (uncertain-push.json); pass `--force` to rebind"
                .to_owned(),
        )),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(IoError::at(&err, &uncertain).into()),
    }
}

fn prepare_rebind(
    store: &BoardStore,
    transport_lock: &BoardTransportLock<'_>,
    ws_lock: &BoardWsLock<'_>,
    rebind: ReattachRebind<'_>,
    settings: &Settings,
) -> Result<PreparedRebind, Error> {
    let cur = ws_lock.binding();
    let endpoint_changed = cur.remote != rebind.remote
        || cur.endpoint != rebind.endpoint
        || cur.ssh_command.as_deref() != rebind.ssh_command;
    let updated_binding = if endpoint_changed {
        if rebind.force_uncertain == ForceMode::Safe {
            ensure_uncertain_push_absent(store.dir())?;
        }
        let next_epoch = cur
            .binding_epoch
            .checked_add(1)
            .ok_or_else(|| Error::Config("board binding_epoch overflowed u64::MAX".to_owned()))?;
        let mut updated = cur.clone();
        updated.binding_epoch = next_epoch;
        updated.remote = rebind.remote.to_owned();
        updated.endpoint = rebind.endpoint.to_owned();
        updated.ssh_command = rebind.ssh_command.map(str::to_owned);
        updated.validate()?;
        Some(updated)
    } else {
        None
    };
    let target_binding = updated_binding.as_ref().unwrap_or(cur);
    if let Some(ref ps) = rebind.published_state
        && !ps.matches_binding(target_binding)
    {
        return Err(Error::Config(
            "reattach published_state pin does not match target board binding".to_owned(),
        ));
    }
    let mut meta = BoardMeta::read(store.dir())?;
    meta.published_state = rebind.published_state;
    let prep_meta = meta.prepare_existing(store.dir(), &settings.failpoints)?;
    let prep_binding = match updated_binding {
        Some(updated) => Some((
            ws_lock.prepare_binding_replacement(transport_lock, &updated)?,
            updated,
        )),
        None => None,
    };
    Ok(PreparedRebind {
        meta: prep_meta,
        binding: prep_binding,
        clear_uncertain: rebind.force_uncertain == ForceMode::Force,
    })
}

pub fn reattach_retained_store(
    settings: Arc<Settings>,
    req: ReattachRequest<'_>,
) -> Result<ReattachOutcome, Error> {
    if !is_valid_board_alias(req.alias) {
        return Err(Error::Config(format!(
            "invalid board alias {:?}",
            req.alias
        )));
    }
    if let Some(ref handle) = req.alias_handle {
        validate_handle_text(handle, &format!("board alias {:?}", req.alias))?;
    }
    req.expected_binding.validate()?;
    if req.expected_binding.dir_name() != req.dir_name {
        return Err(Error::Config(format!(
            "retained board store directory {:?} does not match expected binding",
            req.dir_name
        )));
    }

    let reg_lock = BoardRegistryLock::acquire(&settings, req.deadline, req.cancel)?;
    let mut registry = reg_lock.load()?;
    if registry.boards.contains_key(req.alias) {
        return Err(Error::Config(format!(
            "board alias {:?} is already registered",
            req.alias
        )));
    }
    // Check active board conflicts BEFORE opening or waiting on store locks.
    if let Some(existing_alias) = active_alias_for_board(
        reg_lock.boards_dir(),
        &registry,
        &req.expected_binding.store_id,
        &req.expected_binding.workspace,
        &req.expected_binding.ref_name,
    )? {
        return Err(Error::Config(format!(
            "board is already joined under alias {existing_alias:?}"
        )));
    }

    let store_dir = reg_lock.boards_dir().join(req.dir_name);
    reject_symlink_dir(&store_dir)?;
    if !is_real_directory(&store_dir)? {
        return Err(Error::NotJoined(format!(
            "retained board store no longer exists: {}",
            store_dir.display()
        )));
    }

    let lock_deadline = req.deadline.min(Deadline::after(REATTACH_LOCK_TIMEOUT));
    let store = BoardStore::open(
        Arc::clone(&settings),
        req.dir_name,
        &req.expected_binding.generation,
    )?;
    let mut transport_lock = store.lock_transport(lock_deadline, req.cancel)?;
    let mut ws_lock = store.lock_ws(lock_deadline, req.cancel)?;
    if ws_lock.binding() != req.expected_binding {
        return Ok(ReattachOutcome::StaleBinding {
            observed: Box::new(ws_lock.binding().clone()),
        });
    }

    // Validate and prepare ALL file mutations BEFORE committing any rename.
    let prepared_rebind = match req.rebind {
        Some(rebind) => Some(prepare_rebind(
            &store,
            &transport_lock,
            &ws_lock,
            rebind,
            &settings,
        )?),
        None => None,
    };
    registry.boards.insert(
        req.alias.to_owned(),
        RegistryEntry {
            dir: req.dir_name.to_owned(),
            generation: req.expected_binding.generation.clone(),
            handle: req.alias_handle,
        },
    );
    registry.apply_default(req.alias, req.set_default);
    let prepared_reg = reg_lock.prepare_save(&registry, &settings.failpoints)?;

    // Commit meta.json BEFORE binding.json so an interrupted rebind never leaves an obsolete
    // published_state matching the newly committed binding.
    if let Some(rebind) = prepared_rebind {
        let committed_meta = rebind.meta.commit_rename(&settings.failpoints)?;
        committed_meta.flush(&settings.failpoints)?;
        if let Some((prep_binding, updated)) = rebind.binding {
            ws_lock.commit_binding_replacement(&mut transport_lock, prep_binding, updated)?;
        }
        if rebind.clear_uncertain {
            ws_lock.clear_uncertain_push()?;
        }
    }
    let committed_reg = prepared_reg.commit_rename(&settings.failpoints)?;
    committed_reg.flush(&settings.failpoints)?;

    drop(ws_lock);
    drop(transport_lock);
    drop(reg_lock);
    Ok(ReattachOutcome::Attached(Box::new(BoardStore::open(
        settings,
        req.dir_name,
        &req.expected_binding.generation,
    )?)))
}
