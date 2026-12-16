use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};

use beadroll_core::board::is_valid_board_alias;
use beadroll_core::json::{self, Format, Object, Value};
use beadroll_git::{Cancel, Deadline, IoError};

use super::binding::{has_control, is_hex16, read_regular_json};
use crate::error::Error;
use crate::failpoint::Failpoints;
use crate::fs::{
    FileMode, LockCreate, LockIdentity, LockedFile, OwnerLock, dir_entries, flush_parent,
    private_dir, reject_symlink_dir, write_atomic,
};
use crate::layout;
use crate::settings::Settings;

const REGISTRY_VERSION: u64 = 1;
const MAX_REGISTRY_BYTES: u64 = 1024 * 1024;
const MAX_ALIAS_BYTES: usize = 32;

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
            if s.is_empty() || has_control(s) {
                return Err(Error::Config(format!(
                    "{}: invalid `{key}`",
                    path.display()
                )));
            }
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
    pub fn read(boards_dir: &Path) -> Result<Self, Error> {
        let path = boards_dir.join(layout::BOARD_REGISTRY);
        let Some(obj) = read_regular_json(&path, MAX_REGISTRY_BYTES)? else {
            return Ok(Self::default());
        };
        let version = obj
            .get("version")
            .and_then(Value::as_i64)
            .and_then(|v| u64::try_from(v).ok())
            .ok_or_else(|| Error::Config(format!("{}: missing `version`", path.display())))?;
        if version != REGISTRY_VERSION {
            return Err(Error::Config(format!(
                "{}: unsupported registry version {version}",
                path.display()
            )));
        }
        let handle = parse_optional_handle(&obj, "handle", &path)?;
        let default = match obj.get("default") {
            None | Some(Value::Null) => None,
            Some(Value::Str(s)) => {
                if !is_valid_board_alias(s) {
                    return Err(Error::Config(format!(
                        "{}: invalid default alias {s:?}",
                        path.display()
                    )));
                }
                Some(s.clone())
            }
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
            boards.insert(alias.clone(), parse_registry_entry(alias, value, &path)?);
        }
        Ok(Self {
            version,
            handle,
            default,
            boards,
        })
    }

    pub fn read_and_cleanup(settings: &Settings) -> Result<Self, Error> {
        let boards_dir = settings.home()?.join(layout::BOARDS);
        match std::fs::symlink_metadata(&boards_dir) {
            Ok(meta) if meta.file_type().is_dir() => {}
            Ok(_) => {
                return Err(Error::io_message(format!(
                    "{} is not a directory",
                    boards_dir.display()
                )));
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(err) => return Err(IoError::at(&err, &boards_dir).into()),
        }
        let lock_path = boards_dir.join(layout::BOARD_REGISTRY_LOCK);
        if let Ok(OwnerLock::Acquired(guard)) = LockedFile::try_open_existing(&lock_path) {
            if guard.verify_path(&lock_path).ok() == Some(LockIdentity::Valid) {
                let _ = sweep_retired_dirs(&boards_dir, &settings.failpoints);
            }
            drop(guard);
        }
        Self::read(&boards_dir)
    }

    pub fn write(&self, boards_dir: &Path, failpoints: &Failpoints) -> Result<(), Error> {
        let mut boards_obj = Object::new();
        for (alias, entry) in &self.boards {
            if !is_valid_board_alias(alias) {
                return Err(Error::Config(format!("invalid board alias {alias:?}")));
            }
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
            let mut row = Object::new();
            row.insert("dir".to_owned(), Value::from(entry.dir.as_str()));
            row.insert(
                "generation".to_owned(),
                Value::from(entry.generation.as_str()),
            );
            row.insert(
                "handle".to_owned(),
                match &entry.handle {
                    Some(h) => Value::from(h.as_str()),
                    None => Value::Null,
                },
            );
            boards_obj.insert(alias.clone(), Value::from(row));
        }
        let mut obj = Object::new();
        obj.insert("version".to_owned(), Value::from(REGISTRY_VERSION as i64));
        obj.insert(
            "handle".to_owned(),
            match &self.handle {
                Some(h) => Value::from(h.as_str()),
                None => Value::Null,
            },
        );
        obj.insert(
            "default".to_owned(),
            match &self.default {
                Some(d) => Value::from(d.as_str()),
                None => Value::Null,
            },
        );
        obj.insert("boards".to_owned(), Value::from(boards_obj));
        let text = json::write(&Value::from(obj), Format::INDENTED)?;
        let path = boards_dir.join(layout::BOARD_REGISTRY);
        write_atomic(&path, text.as_bytes(), FileMode::Private, failpoints)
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

pub(crate) fn sweep_retired_dirs(boards_dir: &Path, failpoints: &Failpoints) -> Result<(), Error> {
    let mut removed_any = false;
    for path in dir_entries(boards_dir)? {
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !name.starts_with(layout::BOARD_RETIRED_PREFIX) {
            continue;
        }
        let meta = match std::fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => return Err(IoError::at(&err, &path).into()),
        };
        if meta.file_type().is_dir() {
            std::fs::remove_dir_all(&path).map_err(|err| IoError::at(&err, &path))?;
            removed_any = true;
        }
    }
    if removed_any {
        flush_parent(&boards_dir.join(layout::BOARD_REGISTRY), failpoints)?;
    }
    Ok(())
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
        sweep_retired_dirs(&boards_dir, &settings.failpoints)?;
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

    pub fn save(&self, registry: &BoardRegistry, failpoints: &Failpoints) -> Result<(), Error> {
        registry.write(&self.boards_dir, failpoints)
    }

    pub fn sweep_abandoned_staging(&self, failpoints: &Failpoints) -> Result<(), Error> {
        let mut removed_any = false;
        for path in dir_entries(&self.boards_dir)? {
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if !name.starts_with(layout::BOARD_TMP_PREFIX) {
                continue;
            }
            let meta = match std::fs::symlink_metadata(&path) {
                Ok(meta) => meta,
                Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                Err(err) => return Err(IoError::at(&err, &path).into()),
            };
            if !meta.file_type().is_dir() {
                continue;
            }
            let owner_lock = path.join(layout::BOARD_OWNER_LOCK);
            match LockedFile::try_open_existing(&owner_lock)? {
                OwnerLock::Busy => continue,
                OwnerLock::Acquired(guard) => {
                    drop(guard);
                    std::fs::remove_dir_all(&path).map_err(|err| IoError::at(&err, &path))?;
                    removed_any = true;
                }
                OwnerLock::Missing => {
                    // Safe under registry.lock: live staging creates `.tmp-*` and `.owner.lock`
                    // together while holding registry.lock.
                    std::fs::remove_dir_all(&path).map_err(|err| IoError::at(&err, &path))?;
                    removed_any = true;
                }
            }
        }
        if removed_any {
            flush_parent(&self.boards_dir.join(layout::BOARD_REGISTRY), failpoints)?;
        }
        Ok(())
    }
}
