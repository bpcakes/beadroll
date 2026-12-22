use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use beadroll_git::{Cancel, Deadline, IoError};

use super::BoardStore;
use super::binding::BoardBinding;
use super::preflight::{ensure_all_segments_published, ensure_no_recovery_artifacts};
use super::registry::{BoardRegistry, BoardRegistryLock, parse_store_dir_name};
use crate::error::Error;
use crate::fs::{
    LockCreate, LockIdentity, LockedFile, dir_entries, flush_parent, is_real_directory,
    reject_symlink_dir,
};
use crate::layout;
use crate::settings::Settings;

const FORGET_LOCK_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ForgetTarget<'a> {
    Alias(&'a str),
    StoreHash(&'a str),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ForceMode {
    Safe,
    Force,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LeaveOutcome {
    pub dir: String,
    pub alias: Option<String>,
    pub default_cleared: bool,
    pub remaining: Vec<String>,
}

impl LeaveOutcome {
    fn for_removal(dir: String, alias: Option<String>, registry: &BoardRegistry) -> Self {
        let default_cleared = alias.is_some() && alias == registry.default;
        let remaining = registry
            .boards
            .keys()
            .filter(|name| Some(*name) != alias.as_ref())
            .cloned()
            .collect();
        Self {
            dir,
            alias,
            default_cleared,
            remaining,
        }
    }
}

#[derive(Debug)]
pub struct RetainedStore {
    pub dir: String,
    pub binding: Result<BoardBinding, Error>,
}

pub fn list_retained_stores(settings: &Settings) -> Result<Vec<RetainedStore>, Error> {
    let registry = BoardRegistry::read_and_cleanup(settings)?;
    let boards_dir = settings.home()?.join(layout::BOARDS);
    if !matches!(
        std::fs::symlink_metadata(&boards_dir),
        Ok(meta) if meta.file_type().is_dir()
    ) {
        return Ok(Vec::new());
    }
    let mut retained = Vec::new();
    for path in dir_entries(&boards_dir)? {
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let Some((_, gen_token)) = parse_store_dir_name(name) else {
            continue;
        };
        if registry.boards.values().any(|entry| entry.dir == name) {
            continue;
        }
        let binding = match std::fs::symlink_metadata(&path) {
            Ok(meta) if meta.file_type().is_dir() => match BoardBinding::read(&path) {
                Ok(Some(b)) if b.generation == gen_token && b.dir_name() == name => Ok(b),
                Ok(Some(_)) => Err(Error::Config(format!(
                    "retained board store {name:?} has mismatched binding identity"
                ))),
                Ok(None) => Err(Error::NotJoined(format!(
                    "retained board store {name:?} is missing binding.json"
                ))),
                Err(err) => Err(err),
            },
            Ok(_) => Err(Error::io_message(format!(
                "retained board store path is not a directory: {}",
                path.display()
            ))),
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => Err(IoError::at(&err, &path).into()),
        };
        retained.push(RetainedStore {
            dir: name.to_owned(),
            binding,
        });
    }
    Ok(retained)
}

pub fn leave_alias(
    settings: &Settings,
    alias: &str,
    deadline: Deadline,
    cancel: Option<&Cancel>,
) -> Result<LeaveOutcome, Error> {
    let reg_lock = BoardRegistryLock::acquire(settings, deadline, cancel)?;
    let mut registry = reg_lock.load()?;
    let Some(removed) = registry.boards.remove(alias) else {
        return Err(Error::NotJoined(format!(
            "board alias {alias:?} is not joined"
        )));
    };
    let outcome = LeaveOutcome::for_removal(removed.dir, Some(alias.to_owned()), &registry);
    if outcome.default_cleared {
        registry.default = None;
    }
    reg_lock.save(&registry, &settings.failpoints)?;
    Ok(outcome)
}

fn resolve_forget_target(
    boards_dir: &Path,
    registry: &BoardRegistry,
    target: ForgetTarget<'_>,
) -> Result<(String, String, Option<String>), Error> {
    match target {
        ForgetTarget::Alias(alias) => {
            let Some(entry) = registry.boards.get(alias) else {
                return Err(Error::NotJoined(format!(
                    "board alias {alias:?} is not joined"
                )));
            };
            if let Some((other, _)) = registry
                .boards
                .iter()
                .find(|(k, v)| k.as_str() != alias && v.dir == entry.dir)
            {
                return Err(Error::Config(format!(
                    "cannot forget board store {:?}: alias {other:?} still references it",
                    entry.dir
                )));
            }
            Ok((
                entry.dir.clone(),
                entry.generation.clone(),
                Some(alias.to_owned()),
            ))
        }
        ForgetTarget::StoreHash(hash) => {
            let mut matches = Vec::new();
            for path in dir_entries(boards_dir)? {
                let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                    continue;
                };
                let Some((store_id, generation)) = parse_store_dir_name(name) else {
                    continue;
                };
                if name == hash || store_id == hash {
                    matches.push((name.to_owned(), generation.to_owned()));
                }
            }
            match matches.as_slice() {
                [] => Err(Error::NotJoined(format!(
                    "no retained board store matches {hash:?}"
                ))),
                [(dir, generation)] => {
                    if let Some((alias, _)) = registry.boards.iter().find(|(_, v)| v.dir == *dir) {
                        return Err(Error::Config(format!(
                            "board store {dir:?} is still active under alias {alias:?}; forget via the alias or run `bead board leave {alias}` first"
                        )));
                    }
                    Ok((dir.clone(), generation.clone(), None))
                }
                _ => Err(Error::Config(format!(
                    "multiple board stores match {hash:?}; pass the full `<store_id>-<generation>` directory name"
                ))),
            }
        }
    }
}

fn lock_existing_for_force(
    lock_path: &Path,
    deadline: Deadline,
    cancel: Option<&Cancel>,
) -> Result<Option<LockedFile>, Error> {
    // Under --force, treat missing, symlink, or non-regular lock files as absent so damaged stores
    // remain removable while still waiting (bounded) on genuine live lock holders.
    match std::fs::symlink_metadata(lock_path) {
        Ok(meta) if meta.file_type().is_file() => {}
        Ok(_) => return Ok(None),
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(IoError::at(&err, lock_path).into()),
    }
    let file = match LockedFile::open_until(lock_path, LockCreate::ExistingOnly, deadline, cancel) {
        Ok(file) => file,
        Err(Error::Io(io))
            if matches!(
                io.errno,
                Some(code)
                    if code == rustix::io::Errno::NOENT.raw_os_error()
                        || code == rustix::io::Errno::LOOP.raw_os_error()
            ) =>
        {
            return Ok(None);
        }
        Err(error) => return Err(error),
    };
    if file.verify_path(lock_path)? == LockIdentity::UnlinkedOrReplaced {
        return Err(Error::NotJoined(format!(
            "board lock was unlinked or replaced: {}",
            lock_path.display()
        )));
    }
    Ok(Some(file))
}

fn retire_and_unregister(
    reg_lock: &BoardRegistryLock,
    registry: &mut BoardRegistry,
    store_dir: &Path,
    dir_name: &str,
    alias: Option<&str>,
    failpoints: &crate::failpoint::Failpoints,
) -> Result<PathBuf, Error> {
    let retired_dir = reg_lock
        .boards_dir()
        .join(format!("{}{dir_name}", layout::BOARD_RETIRED_PREFIX));
    match std::fs::symlink_metadata(&retired_dir) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Ok(_) => {
            return Err(Error::io_message(format!(
                "retired destination already exists: {}",
                retired_dir.display()
            )));
        }
        Err(err) => return Err(IoError::at(&err, &retired_dir).into()),
    }

    // Prepare the updated registry BEFORE renaming store_dir so pre-commit errors never mutate disk.
    let prepared_reg = if let Some(alias_name) = alias {
        let mut next = registry.clone();
        next.boards.remove(alias_name);
        if next.default.as_deref() == Some(alias_name) {
            next.default = None;
        }
        let prepared = reg_lock.prepare_save(&next, failpoints)?;
        Some((next, prepared))
    } else {
        None
    };

    std::fs::rename(store_dir, &retired_dir).map_err(|err| IoError::at(&err, &retired_dir))?;

    // Roll back rename ONLY if failure occurs BEFORE registry.json's rename lands.
    if let Err(err) = flush_parent(&retired_dir, failpoints) {
        if std::fs::rename(&retired_dir, store_dir).is_ok() {
            let _ = flush_parent(store_dir, failpoints);
        }
        return Err(err);
    }

    if let Some((next, prepared)) = prepared_reg {
        let committed = match prepared.commit_rename(failpoints) {
            Ok(committed) => committed,
            Err(err) => {
                if std::fs::rename(&retired_dir, store_dir).is_ok() {
                    let _ = flush_parent(store_dir, failpoints);
                }
                return Err(err);
            }
        };
        *registry = next;
        // registry.json no longer references store_dir: never resurrect it if flush fails.
        committed.flush(failpoints)?;
    }
    Ok(retired_dir)
}

pub fn forget_board(
    settings: &Arc<Settings>,
    target: ForgetTarget<'_>,
    force: ForceMode,
    deadline: Deadline,
    cancel: Option<&Cancel>,
) -> Result<LeaveOutcome, Error> {
    let reg_lock = BoardRegistryLock::acquire(settings, deadline, cancel)?;
    let mut registry = reg_lock.load()?;
    let (dir_name, expected_generation, alias) =
        resolve_forget_target(reg_lock.boards_dir(), &registry, target)?;
    let outcome = LeaveOutcome::for_removal(dir_name.clone(), alias.clone(), &registry);
    let store_dir = reg_lock.boards_dir().join(&dir_name);

    // If a prior crash left a dangling alias after store_dir disappeared, clean up registry.json.
    if matches!(
        std::fs::symlink_metadata(&store_dir),
        Err(err) if err.kind() == io::ErrorKind::NotFound
    ) {
        if let Some(ref alias_name) = alias {
            registry.boards.remove(alias_name);
            if outcome.default_cleared {
                registry.default = None;
            }
            reg_lock.save(&registry, &settings.failpoints)?;
            return Ok(outcome);
        }
        return Err(Error::NotJoined(format!(
            "board store {dir_name:?} no longer exists"
        )));
    }
    reject_symlink_dir(&store_dir)?;
    if !is_real_directory(&store_dir)? {
        return Err(Error::io_message(format!(
            "board store path is not a directory: {}",
            store_dir.display()
        )));
    }

    // Clamp store lock acquisition while holding registry.lock so a stalled transport cannot
    // block unrelated board registry mutations indefinitely.
    let lock_deadline = deadline.min(Deadline::after(FORGET_LOCK_TIMEOUT));

    // Locks stay held through rename + registry commit, then unlock before deleting retired_dir.
    let retired_dir = match force {
        ForceMode::Safe => {
            let mut store =
                BoardStore::open(Arc::clone(settings), &dir_name, &expected_generation)?;
            if let Some(alias) = &alias {
                store = store.known_as(alias);
            }
            let transport_lock = store.lock_transport(lock_deadline, cancel)?;
            let ws_lock = store.lock_ws_raw(lock_deadline, cancel)?;
            let sync_command = store.sync_command();
            ensure_no_recovery_artifacts(&store_dir, &sync_command)?;
            ensure_all_segments_published(&store_dir, ws_lock.binding(), &sync_command)?;
            let retired = retire_and_unregister(
                &reg_lock,
                &mut registry,
                &store_dir,
                &dir_name,
                alias.as_deref(),
                &settings.failpoints,
            )?;
            drop(ws_lock);
            drop(transport_lock);
            retired
        }
        ForceMode::Force => {
            let transport_lock = lock_existing_for_force(
                &store_dir.join(layout::BOARD_TRANSPORT_LOCK),
                lock_deadline,
                cancel,
            )?;
            let ws_lock =
                lock_existing_for_force(&store_dir.join(layout::LOCK), lock_deadline, cancel)?;
            let retired = retire_and_unregister(
                &reg_lock,
                &mut registry,
                &store_dir,
                &dir_name,
                alias.as_deref(),
                &settings.failpoints,
            )?;
            drop(ws_lock);
            drop(transport_lock);
            retired
        }
    };

    // Retirement and registry update are already committed: final cleanup is best-effort because
    // sweep_retired_dirs reclaims any leftover `.retired-*` directory on the next read or write.
    if std::fs::remove_dir_all(&retired_dir).is_ok() {
        let _ = flush_parent(&retired_dir, &settings.failpoints);
    }
    Ok(outcome)
}
