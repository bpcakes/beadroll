use std::ffi::OsStr;
use std::fs::{DirBuilder, File};
use std::io;
use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use beadroll_core::board::is_valid_board_alias;
use beadroll_git::{Cancel, Deadline, IoError};
use rustix::fs::{Mode, OFlags};

use super::BoardStore;
use super::binding::BoardBinding;
use super::io::{remove_children_except, validate_handle_text};
use super::leave::ForceMode;
use super::meta::{BoardMeta, PublishedState};
use super::registry::{
    BoardRegistry, BoardRegistryLock, RegistryEntry, SetDefault, parse_store_dir_name,
};
use crate::error::Error;
use crate::fs::{
    LockedFile, dir_entries, flush_parent, is_real_directory, private_dir, reject_symlink_dir,
};
use crate::identity::hex_token;
use crate::layout;
use crate::settings::Settings;

const REATTACH_LOCK_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug)]
pub struct InstallRequest<'a> {
    pub binding: &'a BoardBinding,
    pub meta: &'a BoardMeta,
    pub alias: &'a str,
    pub alias_handle: Option<String>,
    pub set_default: SetDefault,
    pub deadline: Deadline,
    pub cancel: Option<&'a Cancel>,
}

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
pub enum InstallOutcome {
    Installed(Box<BoardStore>),
    RetainedStoreExists {
        dir: String,
        binding: Box<BoardBinding>,
    },
}

#[derive(Debug)]
pub enum ReattachOutcome {
    Attached(Box<BoardStore>),
    StaleBinding { observed: Box<BoardBinding> },
}

#[derive(Debug)]
#[must_use = "install the staged board directory or drop it to discard it"]
pub struct StagedBoardDir {
    path: PathBuf,
    generation: String,
    owner_lock: Option<LockedFile>,
    installed: bool,
}

fn create_private_empty_file(path: &Path) -> Result<(), Error> {
    let flags = OFlags::RDWR | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC | OFlags::NOFOLLOW;
    let file = rustix::fs::open(path, flags, Mode::RUSR | Mode::WUSR)
        .map(File::from)
        .map_err(|err| IoError::at(&io::Error::from(err), path))?;
    let meta = file.metadata().map_err(|err| IoError::at(&err, path))?;
    if (meta.mode() & 0o777) != 0o600 {
        rustix::fs::fchmod(&file, Mode::RUSR | Mode::WUSR)
            .map_err(|err| IoError::at(&io::Error::from(err), path))?;
    }
    Ok(())
}

fn active_alias_for_board(
    boards_dir: &Path,
    registry: &BoardRegistry,
    store_id: &str,
    workspace: &str,
    ref_name: &str,
) -> Result<Option<String>, Error> {
    for (alias, entry) in &registry.boards {
        let Some((entry_store_id, _)) = parse_store_dir_name(&entry.dir) else {
            continue;
        };
        if entry_store_id != store_id {
            continue;
        }
        let store_dir = boards_dir.join(&entry.dir);
        reject_symlink_dir(&store_dir)?;
        if let Some(existing) = BoardBinding::read(&store_dir)?
            && existing.workspace == workspace
            && existing.ref_name == ref_name
        {
            return Ok(Some(alias.clone()));
        }
    }
    Ok(None)
}

fn find_retained_store(
    boards_dir: &Path,
    registry: &BoardRegistry,
    store_id: &str,
    workspace: &str,
    ref_name: &str,
) -> Result<Option<(String, BoardBinding)>, Error> {
    for path in dir_entries(boards_dir)? {
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let Some((entry_store_id, entry_gen)) = parse_store_dir_name(name) else {
            continue;
        };
        if entry_store_id != store_id {
            continue;
        }
        if registry.boards.values().any(|entry| entry.dir == name) {
            continue;
        }
        if !is_real_directory(&path)? {
            continue;
        }
        if let Some(binding) = BoardBinding::read(&path)?
            && binding.generation == entry_gen
            && binding.dir_name() == name
            && binding.workspace == workspace
            && binding.ref_name == ref_name
        {
            return Ok(Some((name.to_owned(), binding)));
        }
    }
    Ok(None)
}

impl StagedBoardDir {
    pub fn begin(
        settings: &Settings,
        deadline: Deadline,
        cancel: Option<&Cancel>,
    ) -> Result<Self, Error> {
        // Hold registry.lock briefly ONLY to create `.tmp-<rand>` and lock `.owner.lock`.
        let reg_lock = BoardRegistryLock::acquire(settings, deadline, cancel)?;
        reg_lock.sweep_abandoned_staging(&settings.failpoints);
        let boards_dir = reg_lock.boards_dir();
        let mut staged_path = None;
        for _ in 0..32 {
            let candidate =
                boards_dir.join(format!("{}{}", layout::BOARD_TMP_PREFIX, hex_token(16)));
            match DirBuilder::new().mode(0o700).create(&candidate) {
                Ok(()) => {
                    staged_path = Some(candidate);
                    break;
                }
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(err) => return Err(IoError::at(&err, &candidate).into()),
            }
        }
        let path = staged_path.ok_or_else(|| {
            Error::io_message(format!(
                "could not allocate board staging directory in {}",
                boards_dir.display()
            ))
        })?;
        private_dir(&path, &settings.failpoints)?;
        let owner_lock = match LockedFile::create_new_locked(&path.join(layout::BOARD_OWNER_LOCK)) {
            Ok(lock) => lock,
            Err(err) => {
                let _ = std::fs::remove_dir_all(&path);
                return Err(err);
            }
        };
        let staged = Self {
            path,
            generation: hex_token(16),
            owner_lock: Some(owner_lock),
            installed: false,
        };
        private_dir(&staged.path.join(layout::EVENTS), &settings.failpoints)?;
        private_dir(
            &staged.path.join(layout::BOARD_CURSORS),
            &settings.failpoints,
        )?;
        create_private_empty_file(&staged.path.join(layout::BOARD_TRANSPORT_LOCK))?;
        create_private_empty_file(&staged.path.join(layout::LOCK))?;
        flush_parent(&staged.path.join(layout::LOCK), &settings.failpoints)?;
        flush_parent(&staged.path, &settings.failpoints)?;
        drop(reg_lock);
        Ok(staged)
    }

    pub fn generation(&self) -> &str {
        &self.generation
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn events_dir(&self) -> PathBuf {
        self.path.join(layout::EVENTS)
    }

    pub fn sync_git_dir(&self) -> PathBuf {
        self.path.join(layout::SYNC_GIT)
    }

    pub fn install(
        mut self,
        settings: Arc<Settings>,
        req: InstallRequest<'_>,
    ) -> Result<InstallOutcome, Error> {
        if !is_valid_board_alias(req.alias) {
            return Err(Error::Config(format!(
                "invalid board alias {:?}",
                req.alias
            )));
        }
        if let Some(ref handle) = req.alias_handle {
            validate_handle_text(handle, &format!("board alias {:?}", req.alias))?;
        }
        if req.binding.generation != self.generation {
            return Err(Error::Config(
                "board binding generation must match the freshly minted staging generation"
                    .to_owned(),
            ));
        }
        req.binding.validate()?;
        req.binding
            .write_existing(&self.path, &settings.failpoints)?;
        req.meta.write_existing(&self.path, &settings.failpoints)?;

        let reg_lock = BoardRegistryLock::acquire(&settings, req.deadline, req.cancel)?;
        let mut registry = reg_lock.load()?;
        if registry.boards.contains_key(req.alias) {
            return Err(Error::Config(format!(
                "board alias {:?} is already registered",
                req.alias
            )));
        }
        if let Some(existing_alias) = active_alias_for_board(
            reg_lock.boards_dir(),
            &registry,
            &req.binding.store_id,
            &req.binding.workspace,
            &req.binding.ref_name,
        )? {
            return Err(Error::Config(format!(
                "board is already joined under alias {existing_alias:?}"
            )));
        }
        if let Some((dir, retained)) = find_retained_store(
            reg_lock.boards_dir(),
            &registry,
            &req.binding.store_id,
            &req.binding.workspace,
            &req.binding.ref_name,
        )? {
            return Ok(InstallOutcome::RetainedStoreExists {
                dir,
                binding: Box::new(retained),
            });
        }

        let dir_name = req.binding.dir_name();
        let final_dir = reg_lock.boards_dir().join(&dir_name);
        if std::fs::symlink_metadata(&final_dir).is_ok() {
            return Err(Error::io_message(format!(
                "board store directory already exists: {}",
                final_dir.display()
            )));
        }

        // Prepare and fsync the updated registry BEFORE renaming the staged directory so
        // pre-commit validation/flush errors never mutate disk state.
        registry.boards.insert(
            req.alias.to_owned(),
            RegistryEntry {
                dir: dir_name.clone(),
                generation: req.binding.generation.clone(),
                handle: req.alias_handle,
            },
        );
        registry.apply_default(req.alias, req.set_default);
        let prepared_reg = reg_lock.prepare_save(&registry, &settings.failpoints)?;
        self.commit_staged_dir(&reg_lock, &dir_name, &final_dir, prepared_reg, &settings)?;
        drop(reg_lock);
        Ok(InstallOutcome::Installed(Box::new(BoardStore::open(
            settings,
            &dir_name,
            &req.binding.generation,
        )?)))
    }

    fn commit_staged_dir(
        &mut self,
        reg_lock: &BoardRegistryLock,
        dir_name: &str,
        final_dir: &Path,
        prepared_reg: super::io::PreparedBoardFile,
        settings: &Settings,
    ) -> Result<(), Error> {
        let owner_path = self.path.join(layout::BOARD_OWNER_LOCK);
        if let Err(err) = std::fs::remove_file(&owner_path)
            && err.kind() != io::ErrorKind::NotFound
        {
            return Err(IoError::at(&err, &owner_path).into());
        }
        if let Err(err) = std::fs::rename(&self.path, final_dir) {
            remove_children_except(&self.path, OsStr::new(layout::BOARD_OWNER_LOCK));
            let _ = std::fs::remove_dir(&self.path);
            self.installed = true;
            drop(self.owner_lock.take());
            return Err(IoError::at(&err, final_dir).into());
        }
        self.installed = true;
        drop(self.owner_lock.take());

        // Only roll back final_dir if failure occurs BEFORE registry.json's rename lands.
        let committed_reg = match flush_parent(final_dir, &settings.failpoints)
            .and_then(|()| prepared_reg.commit_rename(&settings.failpoints))
        {
            Ok(committed) => committed,
            Err(err) => {
                let retired = reg_lock
                    .boards_dir()
                    .join(format!("{}{dir_name}", layout::BOARD_RETIRED_PREFIX));
                if std::fs::rename(final_dir, &retired).is_ok() {
                    let _ = flush_parent(&retired, &settings.failpoints);
                    let _ = std::fs::remove_dir_all(&retired);
                }
                return Err(err);
            }
        };
        // registry.json now references final_dir: never delete final_dir if the post-rename flush fails.
        committed_reg.flush(&settings.failpoints)
    }
}

impl Drop for StagedBoardDir {
    fn drop(&mut self) {
        if !self.installed {
            // Remove all siblings while `.owner.lock` stays linked and flocked so concurrent
            // sweepers observe OwnerLock::Busy and skip; then unlink `.owner.lock` and rmdir.
            let owner_name = OsStr::new(layout::BOARD_OWNER_LOCK);
            remove_children_except(&self.path, owner_name);
            let _ = std::fs::remove_file(self.path.join(owner_name));
            let _ = std::fs::remove_dir(&self.path);
            drop(self.owner_lock.take());
        }
    }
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
    if let Some(existing_alias) = active_alias_for_board(
        reg_lock.boards_dir(),
        &registry,
        &ws_lock.binding().store_id,
        &ws_lock.binding().workspace,
        &ws_lock.binding().ref_name,
    )? {
        return Err(Error::Config(format!(
            "board is already joined under alias {existing_alias:?}"
        )));
    }

    if let Some(rebind) = req.rebind {
        let cur = ws_lock.binding();
        let endpoint_changed = cur.remote != rebind.remote
            || cur.endpoint != rebind.endpoint
            || cur.ssh_command.as_deref() != rebind.ssh_command;
        if endpoint_changed {
            if rebind.force_uncertain == ForceMode::Safe {
                ensure_uncertain_push_absent(store.dir())?;
            }
            let next_epoch = cur.binding_epoch.checked_add(1).ok_or_else(|| {
                Error::Config("board binding_epoch overflowed u64::MAX".to_owned())
            })?;
            let mut updated = cur.clone();
            updated.binding_epoch = next_epoch;
            updated.remote = rebind.remote.to_owned();
            updated.endpoint = rebind.endpoint.to_owned();
            updated.ssh_command = rebind.ssh_command.map(str::to_owned);
            ws_lock.replace_binding(&mut transport_lock, updated)?;
            let mut meta = BoardMeta::read(store.dir())?;
            meta.published_state = rebind.published_state;
            ws_lock.write_meta(&meta)?;
        }
    }

    registry.boards.insert(
        req.alias.to_owned(),
        RegistryEntry {
            dir: req.dir_name.to_owned(),
            generation: req.expected_binding.generation.clone(),
            handle: req.alias_handle,
        },
    );
    registry.apply_default(req.alias, req.set_default);
    reg_lock.save(&registry, &settings.failpoints)?;
    drop(ws_lock);
    drop(transport_lock);
    drop(reg_lock);
    Ok(ReattachOutcome::Attached(Box::new(BoardStore::open(
        settings,
        req.dir_name,
        &req.expected_binding.generation,
    )?)))
}
