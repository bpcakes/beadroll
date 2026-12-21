use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};

use beadroll_core::board::is_valid_board_alias;
use beadroll_core::json::{self, Fields, Format, Object, Value};
use beadroll_git::{Cancel, Deadline, IoError};

use super::binding::BoardBinding;
use super::io::{
    MAX_REGISTRY_BYTES, PreparedBoardFile, is_hex16, read_regular_json, require_u64,
    validate_handle_text,
};
use super::sweep::{has_retired_dirs, sweep_abandoned_staging_dirs, sweep_retired_dirs};
use crate::error::Error;
use crate::failpoint::Failpoints;
use crate::fs::{LockCreate, LockIdentity, LockedFile, OwnerLock, private_dir, reject_symlink_dir};
use crate::settings::Settings;
use crate::{FileKey, layout};

const REGISTRY_VERSION: u64 = 1;
const MAX_ALIAS_BYTES: usize = 32;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AliasChoice<'a> {
    Explicit(&'a str),
    AutoFromRemote(&'a str),
}

fn validate_alias(alias: &str) -> Result<(), Error> {
    if !is_valid_board_alias(alias) {
        return Err(Error::Config(format!("invalid board alias {alias:?}")));
    }
    Ok(())
}

impl AliasChoice<'_> {
    pub(super) fn validate_for_join(self, handle: Option<&str>) -> Result<(), Error> {
        if let Self::Explicit(alias) = self {
            validate_alias(alias)?;
        }
        if let Some(handle) = handle {
            validate_handle_text(handle, "board alias handle")?;
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SetDefault {
    Keep,
    MakeDefault,
    MakeDefaultIfFirst,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RegistryEntry {
    pub dir: String,
    pub generation: String,
    pub handle: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BoardRegistry {
    pub version: u64,
    pub handle: Option<String>,
    pub default: Option<String>,
    pub boards: BTreeMap<String, RegistryEntry>,
}

impl Default for BoardRegistry {
    fn default() -> Self {
        Self {
            version: REGISTRY_VERSION,
            handle: None,
            default: None,
            boards: BTreeMap::new(),
        }
    }
}

pub fn parse_store_dir_name(name: &str) -> Option<(&str, &str)> {
    let (store_id, generation) = name.split_once('-')?;
    if !is_hex16(store_id) || !is_hex16(generation) {
        return None;
    }
    Some((store_id, generation))
}

pub fn default_alias_for_remote(
    remote: &str,
    existing: &BTreeMap<String, RegistryEntry>,
) -> String {
    let trimmed = remote.trim_end_matches('/');
    let trimmed = trimmed.strip_suffix(".git").unwrap_or(trimmed);
    let tail = trimmed
        .rsplit(['/', ':'])
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or("board");
    let mut slug = String::with_capacity(tail.len().min(MAX_ALIAS_BYTES));
    let mut prev_dash = false;
    for ch in tail.chars() {
        let lower = ch.to_ascii_lowercase();
        if lower.is_ascii_lowercase() || lower.is_ascii_digit() || matches!(lower, '.' | '_') {
            slug.push(lower);
            prev_dash = false;
        } else if !prev_dash {
            slug.push('-');
            prev_dash = true;
        }
    }
    let trimmed = slug.trim_matches(['.', '_', '-']);
    let mut base = trimmed
        .get(..trimmed.len().min(MAX_ALIAS_BYTES))
        .unwrap_or(trimmed)
        .trim_matches(['.', '-', '_'])
        .to_owned();
    if !is_valid_board_alias(&base) {
        base = "board".to_owned();
    }
    if !existing.contains_key(&base) {
        return base;
    }
    for n in 2u32.. {
        let suffix = format!("-{n}");
        let keep = MAX_ALIAS_BYTES.saturating_sub(suffix.len());
        let stem = base
            .get(..base.len().min(keep))
            .unwrap_or(&base)
            .trim_end_matches(['.', '-', '_']);
        let stem = if stem.is_empty() { "b" } else { stem };
        let candidate = format!("{stem}{suffix}");
        if is_valid_board_alias(&candidate) && !existing.contains_key(&candidate) {
            return candidate;
        }
    }
    base
}

fn parse_optional_handle(obj: &Object, key: &str, path: &Path) -> Result<Option<String>, Error> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Str(s)) => {
            validate_handle_text(s, &path.display().to_string())?;
            Ok(Some(s.clone()))
        }
        Some(_) => Err(Error::Config(format!(
            "{}: `{key}` must be a string or null",
            path.display()
        ))),
    }
}

fn parse_registry_entry(alias: &str, value: &Value, path: &Path) -> Result<RegistryEntry, Error> {
    if !is_valid_board_alias(alias) {
        return Err(Error::Config(format!(
            "{}: invalid board alias {alias:?}",
            path.display()
        )));
    }
    let Value::Object(entry_obj) = value else {
        return Err(Error::Config(format!(
            "{}: board entry {alias:?} must be an object",
            path.display()
        )));
    };
    let dir = entry_obj
        .get("dir")
        .and_then(Value::as_str)
        .ok_or_else(|| Error::Config(format!("{}: missing `dir` for {alias:?}", path.display())))?
        .to_owned();
    let generation = entry_obj
        .get("generation")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            Error::Config(format!(
                "{}: missing `generation` for {alias:?}",
                path.display()
            ))
        })?
        .to_owned();
    let Some((_, dir_gen)) = parse_store_dir_name(&dir) else {
        return Err(Error::Config(format!(
            "{}: invalid store directory {dir:?} for {alias:?}",
            path.display()
        )));
    };
    if dir_gen != generation {
        return Err(Error::Config(format!(
            "{}: generation mismatch for {alias:?}",
            path.display()
        )));
    }
    let handle = parse_optional_handle(entry_obj, "handle", path)?;
    Ok(RegistryEntry {
        dir,
        generation,
        handle,
    })
}

impl BoardRegistry {
    pub fn resolve_alias(&self, choice: AliasChoice<'_>) -> Result<String, Error> {
        match choice {
            AliasChoice::Explicit(alias) => {
                validate_alias(alias)?;
                if self.boards.contains_key(alias) {
                    return Err(Error::Config(format!(
                        "board alias {alias:?} is already registered"
                    )));
                }
                Ok(alias.to_owned())
            }
            AliasChoice::AutoFromRemote(remote) => {
                Ok(default_alias_for_remote(remote, &self.boards))
            }
        }
    }

    pub fn validate(&self) -> Result<(), Error> {
        if self.version != REGISTRY_VERSION {
            return Err(Error::Config(format!(
                "unsupported board registry version {}",
                self.version
            )));
        }
        if let Some(ref handle) = self.handle {
            validate_handle_text(handle, "board registry")?;
        }
        for (alias, entry) in &self.boards {
            validate_alias(alias)?;
            let Some((_, dir_gen)) = parse_store_dir_name(&entry.dir) else {
                return Err(Error::Config(format!(
                    "invalid board store directory {:?}",
                    entry.dir
                )));
            };
            if dir_gen != entry.generation {
                return Err(Error::Config(format!(
                    "registry generation mismatch for {alias:?}"
                )));
            }
            if let Some(ref handle) = entry.handle {
                validate_handle_text(handle, &format!("board alias {alias:?}"))?;
            }
        }
        if let Some(ref default_alias) = self.default {
            if !is_valid_board_alias(default_alias) {
                return Err(Error::Config(format!(
                    "invalid default board alias {default_alias:?}"
                )));
            }
            if !self.boards.contains_key(default_alias) {
                return Err(Error::Config(format!(
                    "default board alias {default_alias:?} is not registered"
                )));
            }
        }
        Ok(())
    }

    pub fn read(boards_dir: &Path) -> Result<Self, Error> {
        let path = boards_dir.join(layout::BOARD_REGISTRY);
        let Some(obj) = read_regular_json(&path, MAX_REGISTRY_BYTES)? else {
            return Ok(Self::default());
        };
        Self::decode(obj, &path)
    }

    fn decode(obj: Object, path: &Path) -> Result<Self, Error> {
        let version = require_u64(&obj, "version", path)?;
        if version != REGISTRY_VERSION {
            return Err(Error::Config(format!(
                "{}: unsupported registry version {version}",
                path.display()
            )));
        }
        let handle = parse_optional_handle(&obj, "handle", path)?;
        let default = match obj.get("default") {
            None | Some(Value::Null) => None,
            Some(Value::Str(s)) => Some(s.clone()),
            Some(_) => {
                return Err(Error::Config(format!(
                    "{}: `default` must be a string or null",
                    path.display()
                )));
            }
        };
        let Some(Value::Object(boards_obj)) = obj.get("boards") else {
            return Err(Error::Config(format!(
                "{}: missing or invalid `boards` object",
                path.display()
            )));
        };
        let mut boards = BTreeMap::new();
        for (alias, value) in boards_obj.iter() {
            boards.insert(alias.clone(), parse_registry_entry(alias, value, path)?);
        }
        let registry = Self {
            version,
            handle,
            default,
            boards,
        };
        registry.validate()?;
        Ok(registry)
    }

    pub fn read_and_cleanup(settings: &Settings) -> Result<Self, Error> {
        Self::read_selection(settings).map(|(registry, _)| registry)
    }

    pub fn read_selection(settings: &Settings) -> Result<(Self, Option<FileKey>), Error> {
        let boards_dir = settings.home()?.join(layout::BOARDS);
        match std::fs::symlink_metadata(&boards_dir) {
            Ok(meta) if meta.file_type().is_dir() => {}
            Ok(_) => {
                return Err(Error::io_message(format!(
                    "{} is not a directory",
                    boards_dir.display()
                )));
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                return Ok((Self::default(), None));
            }
            Err(err) => return Err(IoError::at(&err, &boards_dir).into()),
        }
        if has_retired_dirs(&boards_dir) {
            let lock_path = boards_dir.join(layout::BOARD_REGISTRY_LOCK);
            if let Ok(OwnerLock::Acquired(guard)) = LockedFile::try_open_existing(&lock_path) {
                if guard.verify_path(&lock_path).ok() == Some(LockIdentity::Valid) {
                    sweep_retired_dirs(&boards_dir, &settings.failpoints);
                }
                drop(guard);
            }
        }
        let dir_fd = super::dir_io::open_existing_dir_nofollow(&boards_dir)?;
        let path = boards_dir.join(layout::BOARD_REGISTRY);
        let Some((obj, key)) = super::dir_io::read_keyed_json_at(
            dir_fd,
            std::ffi::OsStr::new(layout::BOARD_REGISTRY),
            &path,
            MAX_REGISTRY_BYTES,
        )?
        else {
            return Ok((Self::default(), None));
        };
        Ok((Self::decode(obj, &path)?, Some(key)))
    }

    fn encode(&self) -> Result<Vec<u8>, Error> {
        self.validate()?;
        let mut boards = Fields::new();
        for (alias, entry) in &self.boards {
            let row = Fields::new()
                .with("dir", entry.dir.as_str())
                .with("generation", entry.generation.as_str())
                .with("handle", entry.handle.as_deref());
            boards.set(alias, row);
        }
        let obj = Fields::new()
            .with("version", REGISTRY_VERSION as i64)
            .with("handle", self.handle.as_deref())
            .with("default", self.default.as_deref())
            .with("boards", boards);
        Ok(json::write(&obj.into_value(), Format::INDENTED)?.into_bytes())
    }

    pub(super) fn prepare_write(
        &self,
        boards_dir: &Path,
        failpoints: &Failpoints,
    ) -> Result<PreparedBoardFile, Error> {
        let bytes = self.encode()?;
        PreparedBoardFile::prepare(
            boards_dir,
            layout::BOARD_REGISTRY,
            &bytes,
            MAX_REGISTRY_BYTES,
            failpoints,
        )
    }

    pub(super) fn register(
        &mut self,
        alias: &str,
        binding: &BoardBinding,
        handle: Option<String>,
        mode: SetDefault,
    ) {
        self.boards.insert(
            alias.to_owned(),
            RegistryEntry {
                dir: binding.dir_name(),
                generation: binding.generation.clone(),
                handle,
            },
        );
        self.apply_default(alias, mode);
    }

    pub fn apply_default(&mut self, alias: &str, mode: SetDefault) {
        match mode {
            SetDefault::Keep => {}
            SetDefault::MakeDefault => self.default = Some(alias.to_owned()),
            SetDefault::MakeDefaultIfFirst => {
                if self.default.is_none() && self.boards.len() == 1 {
                    self.default = Some(alias.to_owned());
                }
            }
        }
    }
}

#[derive(Debug)]
#[must_use = "dropping BoardRegistryLock releases registry.lock"]
pub struct BoardRegistryLock {
    boards_dir: PathBuf,
    _file: LockedFile,
}

impl BoardRegistryLock {
    pub fn acquire(
        settings: &Settings,
        deadline: Deadline,
        cancel: Option<&Cancel>,
    ) -> Result<Self, Error> {
        if let Some(cancel) = cancel {
            cancel.check()?;
        }
        if deadline.expired() {
            return Err(Error::Timeout);
        }
        let home = settings.home()?;
        let boards_dir = home.join(layout::BOARDS);
        reject_symlink_dir(&boards_dir)?;
        private_dir(&home, &settings.failpoints)?;
        private_dir(&boards_dir, &settings.failpoints)?;
        let lock_path = boards_dir.join(layout::BOARD_REGISTRY_LOCK);
        let file = LockedFile::open_until(&lock_path, LockCreate::Create, deadline, cancel)?;
        if file.verify_path(&lock_path)? == LockIdentity::UnlinkedOrReplaced {
            return Err(Error::io_message(format!(
                "board registry lock was replaced while acquiring: {}",
                lock_path.display()
            )));
        }
        sweep_retired_dirs(&boards_dir, &settings.failpoints);
        Ok(Self {
            boards_dir,
            _file: file,
        })
    }

    pub fn boards_dir(&self) -> &Path {
        &self.boards_dir
    }

    pub fn load(&self) -> Result<BoardRegistry, Error> {
        BoardRegistry::read(&self.boards_dir)
    }

    pub(super) fn load_for_join(
        &self,
        choice: AliasChoice<'_>,
        binding: &BoardBinding,
    ) -> Result<(BoardRegistry, String), Error> {
        let registry = self.load()?;
        let alias = registry.resolve_alias(choice)?;
        for (active, entry) in &registry.boards {
            let Some((store_id, _)) = parse_store_dir_name(&entry.dir) else {
                continue;
            };
            if store_id != binding.store_id {
                continue;
            }
            let store_dir = self.boards_dir.join(&entry.dir);
            reject_symlink_dir(&store_dir)?;
            let Some(existing) = BoardBinding::read(&store_dir)? else {
                return Err(Error::Config(format!(
                    "active board alias {active:?} references store {:?} with missing binding.json; repair or run `bead board leave {active} --forget --force` first",
                    entry.dir
                )));
            };
            if existing.workspace == binding.workspace && existing.ref_name == binding.ref_name {
                return Err(Error::Config(format!(
                    "board is already joined under alias {active:?}"
                )));
            }
        }
        Ok((registry, alias))
    }

    pub(super) fn prepare_save(
        &self,
        registry: &BoardRegistry,
        failpoints: &Failpoints,
    ) -> Result<PreparedBoardFile, Error> {
        registry.prepare_write(&self.boards_dir, failpoints)
    }

    pub fn save(&self, registry: &BoardRegistry, failpoints: &Failpoints) -> Result<(), Error> {
        let prepared = self.prepare_save(registry, failpoints)?;
        let committed = prepared.commit_rename(failpoints)?;
        committed.flush(failpoints)
    }

    pub fn sweep_abandoned_staging(&self, failpoints: &Failpoints) {
        sweep_abandoned_staging_dirs(&self.boards_dir, failpoints);
    }
}
