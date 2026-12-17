use std::ffi::OsStr;
use std::fs::{DirBuilder, File};
use std::io;
use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use beadroll_core::board::is_valid_board_alias;
use beadroll_git::{Cancel, Deadline, IoError};
use rustix::fs::{Mode, OFlags};

use super::BoardStore;
use super::binding::BoardBinding;
use super::io::{remove_children_except, validate_handle_text};
use super::meta::BoardMeta;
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
pub enum InstallOutcome {
    Installed(Box<BoardStore>),
    RetainedStoreExists {
        dir: String,
        binding: Box<BoardBinding>,
    },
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

pub(super) fn active_alias_for_board(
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
        match BoardBinding::read(&store_dir)? {
            Some(existing) if existing.workspace == workspace && existing.ref_name == ref_name => {
                return Ok(Some(alias.clone()));
            }
            Some(_) => {}
            None => {
                return Err(Error::Config(format!(
                    "active board alias {alias:?} references store {:?} with missing binding.json; repair or run `bead board leave {alias} --forget --force` first",
                    entry.dir
                )));
            }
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
        if let Some(ref ps) = req.meta.published_state
            && !ps.matches_binding(req.binding)
        {
            return Err(Error::Config(
                "install published_state pin does not match board binding".to_owned(),
            ));
        }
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
        let opened = BoardStore::open(settings, &dir_name, &req.binding.generation)?;
        drop(reg_lock);
        Ok(InstallOutcome::Installed(Box::new(opened)))
    }

    fn commit_staged_dir(
        &mut self,
        reg_lock: &BoardRegistryLock,
        dir_name: &str,
        final_dir: &Path,
        prepared_reg: super::io::PreparedBoardFile,
        settings: &Settings,
    ) -> Result<(), Error> {
        // Keep `.owner.lock` linked across rename so a crash before rename never strands a
        // populated, lockless `.tmp-*` directory.
        if let Err(err) = std::fs::rename(&self.path, final_dir) {
            let owner_name = OsStr::new(layout::BOARD_OWNER_LOCK);
            remove_children_except(&self.path, owner_name);
            let _ = std::fs::remove_file(self.path.join(owner_name));
            let _ = std::fs::remove_dir(&self.path);
            self.installed = true;
            drop(self.owner_lock.take());
            return Err(IoError::at(&err, final_dir).into());
        }
        self.installed = true;
        let final_owner = final_dir.join(layout::BOARD_OWNER_LOCK);
        let owner_removed = match std::fs::remove_file(&final_owner) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(Error::from(IoError::at(&err, &final_owner))),
        };
        drop(self.owner_lock.take());

        // Only roll back final_dir if failure occurs BEFORE registry.json's rename lands.
        let committed_reg = match owner_removed
            .and_then(|()| flush_parent(final_dir, &settings.failpoints))
            .and_then(|()| prepared_reg.commit_rename(&settings.failpoints))
        {
            Ok(committed) => committed,
            Err(err) => {
                let retired = reg_lock
                    .boards_dir()
                    .join(format!("{}{dir_name}", layout::BOARD_RETIRED_PREFIX));
                if std::fs::rename(final_dir, &retired).is_ok()
                    && flush_parent(&retired, &settings.failpoints).is_ok()
                {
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
