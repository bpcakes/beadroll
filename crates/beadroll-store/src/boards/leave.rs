use std::fs::File;
use std::io::{self, Read as _, Seek as _, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use beadroll_core::id::ReplicaId;
use beadroll_core::published::is_segment_file;
use beadroll_git::{Cancel, Deadline, IoError};
use rustix::fs::{Mode, OFlags};

use super::BoardStore;
use super::binding::BoardBinding;
use super::hash::git_blob_oid_from_file;
use super::meta::{BoardMeta, PublishedState};
use super::registry::{BoardRegistry, BoardRegistryLock, parse_store_dir_name};
use crate::error::Error;
use crate::fs::{
    LockCreate, LockIdentity, LockedFile, dir_entries, flush_parent, is_real_directory,
    reject_symlink_dir,
};
use crate::layout;
use crate::settings::Settings;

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
}

pub fn list_retained_stores(settings: &Settings) -> Result<Vec<(String, BoardBinding)>, Error> {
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
        if !is_real_directory(&path)? {
            continue;
        }
        if let Some(binding) = BoardBinding::read(&path)?
            && binding.generation == gen_token
        {
            retained.push((name.to_owned(), binding));
        }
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
    if registry.default.as_deref() == Some(alias) {
        registry.default = None;
    }
    reg_lock.save(&registry, &settings.failpoints)?;
    Ok(LeaveOutcome {
        dir: removed.dir,
        alias: Some(alias.to_owned()),
    })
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

fn ensure_no_recovery_artifacts(store_dir: &Path) -> Result<(), Error> {
    let uncertain = store_dir.join(layout::BOARD_UNCERTAIN_PUSH);
    match std::fs::symlink_metadata(&uncertain) {
        Ok(_) => {
            return Err(Error::Config(
                "board has an unreconciled uncertain push (uncertain-push.json); run `bead board sync` or pass `--force`"
                    .to_owned(),
            ));
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(IoError::at(&err, &uncertain).into()),
    }
    for entry in dir_entries(store_dir)? {
        if let Some(name) = entry.file_name().and_then(|n| n.to_str())
            && name.starts_with(layout::BOARD_REKEY_PREFIX)
        {
            return Err(Error::Config(format!(
                "board has an unfinished rekey staging directory ({name}); complete recovery or pass `--force`"
            )));
        }
    }
    let events_dir = store_dir.join(layout::EVENTS);
    if std::fs::symlink_metadata(&events_dir).is_ok() {
        reject_symlink_dir(&events_dir)?;
        for entry in dir_entries(&events_dir)? {
            let name = entry.file_name().unwrap_or_default().to_string_lossy();
            if name.contains(".fork-") || name.contains(".torn-") {
                return Err(Error::Config(format!(
                    "board has recovery artifact {name:?}; inspect it or pass `--force`"
                )));
            }
            reject_symlink_dir(&entry)?;
            if is_real_directory(&entry)? {
                for file in dir_entries(&entry)? {
                    let fname = file.file_name().unwrap_or_default().to_string_lossy();
                    if fname.contains(".fork-") || fname.contains(".torn-") {
                        return Err(Error::Config(format!(
                            "board has recovery artifact {fname:?}; inspect it or pass `--force`"
                        )));
                    }
                }
            }
        }
    }
    Ok(())
}

fn ensure_all_segments_published(store_dir: &Path, binding: &BoardBinding) -> Result<(), Error> {
    let events_dir = store_dir.join(layout::EVENTS);
    if matches!(
        std::fs::symlink_metadata(&events_dir),
        Err(err) if err.kind() == io::ErrorKind::NotFound
    ) {
        return Ok(());
    }
    reject_symlink_dir(&events_dir)?;
    let meta = BoardMeta::read(store_dir)?;
    let confirmed: Option<&PublishedState> = meta
        .published_state
        .as_ref()
        .filter(|state| state.matches_binding(binding));

    for folder in dir_entries(&events_dir)? {
        let Some(replica_name) = folder.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if ReplicaId::parse(replica_name).is_none() {
            continue;
        }
        reject_symlink_dir(&folder)?;
        if !is_real_directory(&folder)? {
            continue;
        }
        for file_path in dir_entries(&folder)? {
            let Some(file_name) = file_path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if !is_segment_file(file_name) {
                continue;
            }
            let mut file = rustix::fs::open(
                &file_path,
                OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
                Mode::empty(),
            )
            .map(File::from)
            .map_err(|err| IoError::at(&io::Error::from(err), &file_path))?;
            let fmeta = file
                .metadata()
                .map_err(|err| IoError::at(&err, &file_path))?;
            if !fmeta.file_type().is_file() {
                return Err(IoError::at(
                    &io::Error::new(io::ErrorKind::InvalidInput, "segment is not a regular file"),
                    &file_path,
                )
                .into());
            }
            let len = fmeta.len();
            if len > 0 {
                let mut last = [0u8];
                file.seek(SeekFrom::Start(len - 1))
                    .and_then(|_| file.read_exact(&mut last))
                    .map_err(|err| IoError::at(&err, &file_path))?;
                if last != *b"\n" {
                    return Err(Error::Config(format!(
                        "board segment events/{replica_name}/{file_name} has an unrepaired tail; run `bead board sync` or pass `--force`"
                    )));
                }
            }
            let rel_path = format!("events/{replica_name}/{file_name}");
            let Some(expected) = confirmed.and_then(|state| state.segments.get(&rel_path)) else {
                return Err(Error::Config(format!(
                    "board has unpublished local segment {rel_path}; run `bead board sync` or pass `--force`"
                )));
            };
            if expected.len != len {
                return Err(Error::Config(format!(
                    "board has unpublished local writes in {rel_path}; run `bead board sync` or pass `--force`"
                )));
            }
            let actual_oid =
                git_blob_oid_from_file(binding.object_format, &mut file, &file_path, len)?;
            if actual_oid != expected.oid {
                return Err(Error::Config(format!(
                    "board segment {rel_path} differs from last published digest; run `bead board sync` or pass `--force`"
                )));
            }
        }
    }
    Ok(())
}

fn lock_existing_if_present(
    lock_path: &Path,
    deadline: Deadline,
    cancel: Option<&Cancel>,
) -> Result<Option<LockedFile>, Error> {
    let file = match LockedFile::open_until(lock_path, LockCreate::ExistingOnly, deadline, cancel) {
        Ok(file) => file,
        Err(Error::Io(io)) if io.errno == Some(rustix::io::Errno::NOENT.raw_os_error()) => {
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
    if std::fs::symlink_metadata(&retired_dir).is_ok() {
        reject_symlink_dir(&retired_dir)?;
        std::fs::remove_dir_all(&retired_dir).map_err(|err| IoError::at(&err, &retired_dir))?;
    }
    std::fs::rename(store_dir, &retired_dir).map_err(|err| IoError::at(&err, &retired_dir))?;
    let committed = flush_parent(&retired_dir, failpoints).and_then(|()| {
        if let Some(alias_name) = alias {
            registry.boards.remove(alias_name);
            if registry.default.as_deref() == Some(alias_name) {
                registry.default = None;
            }
            reg_lock.save(registry, failpoints)?;
        }
        Ok(())
    });
    if let Err(err) = committed {
        if std::fs::rename(&retired_dir, store_dir).is_ok() {
            let _ = flush_parent(store_dir, failpoints);
        }
        return Err(err);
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
    let store_dir = reg_lock.boards_dir().join(&dir_name);

    // If a prior crash happened between retiring the dir and updating registry.json, finish cleanup.
    if matches!(
        std::fs::symlink_metadata(&store_dir),
        Err(err) if err.kind() == io::ErrorKind::NotFound
    ) {
        if let Some(ref alias_name) = alias {
            registry.boards.remove(alias_name);
            if registry.default.as_deref() == Some(alias_name.as_str()) {
                registry.default = None;
            }
            reg_lock.save(&registry, &settings.failpoints)?;
            return Ok(LeaveOutcome {
                dir: dir_name,
                alias,
            });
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

    // Locks stay held through rename + registry update, then unlock before deleting retired_dir.
    let retired_dir = match force {
        ForceMode::Safe => {
            let store = BoardStore::open(Arc::clone(settings), &dir_name, &expected_generation)?;
            let transport_lock = store.lock_transport(deadline, cancel)?;
            let ws_lock = store.lock_ws(deadline, cancel)?;
            ensure_no_recovery_artifacts(&store_dir)?;
            ensure_all_segments_published(&store_dir, ws_lock.binding())?;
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
            let transport_lock = lock_existing_if_present(
                &store_dir.join(layout::BOARD_TRANSPORT_LOCK),
                deadline,
                cancel,
            )?;
            let ws_lock =
                lock_existing_if_present(&store_dir.join(layout::LOCK), deadline, cancel)?;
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

    std::fs::remove_dir_all(&retired_dir).map_err(|err| IoError::at(&err, &retired_dir))?;
    flush_parent(&retired_dir, &settings.failpoints)?;
    Ok(LeaveOutcome {
        dir: dir_name,
        alias,
    })
}
