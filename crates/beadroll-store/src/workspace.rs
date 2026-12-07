mod lock;
mod remote;

use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::layout;
use beadroll_core::json::{self, Format, Object, Value};
use beadroll_core::metadata::Metadata;
use beadroll_core::text::repr_str;
use beadroll_git::normalize_remote;

use crate::discover::anchored;
use crate::error::Error;
use crate::fs::{Unreadable, read_json_keyed, write_atomic_keyed};
use crate::journal::paths::FileStamp;
use crate::listing::Claims;
use crate::memo::FileKey;
use crate::settings::{Clock, Settings, normalize_path};

pub use lock::WorkspaceLock;
pub use remote::{Endpoint, RemoteSource};
pub(crate) use remote::{configured_url, listed_url};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MetadataRead {
    Lenient,
    Strict,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PublicationState {
    Published,
    Unpublished,
}

#[derive(Clone, Copy, Debug)]
struct CommandState {
    effect: CommitState,
    publication: PublicationState,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CommitState {
    Unchanged,
    Committed,
}

impl CommandState {
    const NEW: Self = Self {
        effect: CommitState::Unchanged,
        publication: PublicationState::Published,
    };

    fn committed(self) -> Self {
        Self {
            effect: CommitState::Committed,
            ..self
        }
    }

    fn publication(self, publication: PublicationState) -> Self {
        Self {
            publication,
            ..self
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LockState {
    Unlocked,
    Locked,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LockPhase {
    Unlocked,
    Guarded,
    External,
}

pub(crate) const DEFAULT_REF: &str = "refs/beads/journal";
pub const REMOTE_REF: &str = "refs/beads/remote";

#[derive(Debug)]
pub struct Workspace {
    pub id: String,
    pub name: Option<OsString>,
    pub origin: Option<OsString>,
    pub origin_push: bool,
    pub config: Object,
    pub derived: Option<String>,
    pub dir: PathBuf,
    pub events_dir: PathBuf,
    pub settings: Arc<Settings>,
    holding: Cell<LockPhase>,
    command: Cell<CommandState>,
    pub(crate) claims: RefCell<Claims>,
    pub(crate) unrelated_segments: RefCell<HashMap<PathBuf, FileStamp>>,
    meta_read: RefCell<Option<(FileKey, MetaRead)>>,
}

type MetaRead = Result<Arc<Metadata>, String>;

impl Workspace {
    pub fn new(
        settings: Arc<Settings>,
        id: &str,
        name: Option<OsString>,
        origin: Option<OsString>,
        config: Object,
    ) -> Result<Workspace, Error> {
        if !opaque_token(id) {
            return Err(Error::Config(format!(
                "workspace id must be an opaque token, not a path: {}",
                repr_str(id)
            )));
        }
        let dir = settings.home()?.join(id);
        Ok(Workspace {
            id: id.to_owned(),
            name,
            origin: origin.filter(|origin| !origin.is_empty()),
            origin_push: false,
            config,
            derived: None,
            events_dir: dir.join(layout::EVENTS),
            dir,
            settings,
            holding: Cell::new(LockPhase::Unlocked),
            command: Cell::new(CommandState::NEW),
            claims: RefCell::new(Claims::default()),
            unrelated_segments: RefCell::new(HashMap::new()),
            meta_read: RefCell::new(None),
        })
    }

    pub fn holding(&self) -> bool {
        self.lock_state() == LockState::Locked
    }

    pub fn lock_state(&self) -> LockState {
        match self.holding.get() {
            LockPhase::Unlocked => LockState::Unlocked,
            LockPhase::Guarded | LockPhase::External => LockState::Locked,
        }
    }

    pub(crate) fn is_guarded(&self) -> bool {
        self.holding.get() == LockPhase::Guarded
    }

    pub(crate) fn enter_guarded_lock(&self) {
        self.holding.set(LockPhase::Guarded);
        *self.claims.borrow_mut() = Claims::default();
        self.unrelated_segments.borrow_mut().clear();
    }

    pub(crate) fn leave_guarded_lock(&self) {
        self.holding.set(LockPhase::Unlocked);
        *self.claims.borrow_mut() = Claims::default();
        self.unrelated_segments.borrow_mut().clear();
    }

    pub fn set_holding(&self, holding: LockState) {
        match (self.holding.get(), holding) {
            (LockPhase::Guarded, _) => {}
            (_, LockState::Locked) => {
                self.holding.set(LockPhase::External);
                *self.claims.borrow_mut() = Claims::default();
                self.unrelated_segments.borrow_mut().clear();
            }
            (LockPhase::External, LockState::Unlocked) => {
                self.holding.set(LockPhase::Unlocked);
                *self.claims.borrow_mut() = Claims::default();
                self.unrelated_segments.borrow_mut().clear();
            }
            (LockPhase::Unlocked, LockState::Unlocked) => {}
        }
    }

    pub fn forget_claims(&self, written: &Path) {
        self.claims.borrow_mut().forget(written);
    }

    pub fn wrote(&self) -> bool {
        self.command.get().publication == PublicationState::Unpublished
    }

    pub fn set_wrote(&self, wrote: PublicationState) {
        self.command.set(self.command.get().publication(wrote));
    }

    pub fn committed(&self) -> bool {
        self.command.get().effect == CommitState::Committed
    }

    pub fn record_commit(&self) {
        self.command.set(self.command.get().committed());
    }

    pub fn config_str(&self, key: &str) -> Option<&str> {
        match self.config.get(key) {
            Some(Value::Str(value)) => Some(value),
            _ => None,
        }
    }

    pub fn meta(&self, metadata_read: MetadataRead) -> Result<Arc<Object>, Error> {
        self.metadata(metadata_read)
            .map(|meta| Arc::new((*meta).clone().into_object()))
    }

    pub fn metadata(&self, strict: MetadataRead) -> Result<Arc<Metadata>, Error> {
        let path = self.dir.join(layout::META);
        let problem = match self.read_meta(&path) {
            Ok(meta) => return Ok(meta),
            Err(problem) => problem,
        };
        if strict == MetadataRead::Lenient {
            return Ok(Arc::default());
        }
        Err(Error::io_message(format!(
            "{} cannot be used ({problem}): it records the coordination remote last used here; \
             repair it, or name the remote with --remote, which rewrites it",
            path.display()
        )))
    }

    fn read_meta(&self, path: &Path) -> MetaRead {
        if let Some(now) = FileKey::of(path)
            && let Some((key, read)) = &*self.meta_read.borrow()
            && *key == now
        {
            return read.clone();
        }
        let (read, key) = read_json_keyed(path, |bytes| {
            Metadata::read(bytes).map_err(|error| error.to_string())
        });
        let read = match read {
            Err(Unreadable::Missing) => Ok(Arc::default()),
            Ok(Some(meta)) if matches!(meta.value("remote"), None | Some(Value::Str(_))) => {
                Ok(Arc::new(meta))
            }
            Ok(_) => Err("not an object with a string remote".to_owned()),
            Err(Unreadable::Other(problem)) => Err(problem),
        };
        *self.meta_read.borrow_mut() = key.map(|key| (key, read.clone()));
        read
    }

    pub fn save_meta(&self, values: &[(&str, Value)]) -> Result<(), Error> {
        let mut meta = match self.metadata(MetadataRead::Strict) {
            Ok(meta) => {
                self.meta_read.replace(None);
                Arc::unwrap_or_clone(meta).into_object()
            }
            Err(_) => {
                let remote = values.iter().find(|(key, _)| *key == "remote");
                if !remote.is_some_and(|(_, value)| value.truthy()) {
                    return Ok(());
                }
                Object::new()
            }
        };
        for (key, value) in values {
            if value.truthy() || (*key == "published" && matches!(value, Value::Object(_))) {
                meta.insert((*key).to_owned(), value.clone());
            } else if matches!(value, Value::Null) {
                meta.shift_remove(*key);
            }
        }
        if let Some(Value::Str(remote)) = meta.get("remote")
            && self.is_origin_chosen(OsStr::new(remote))?
        {
            meta.shift_remove("remote");
        }
        self.write_meta_object(meta)
    }

    pub fn drop_remembered_origin(&self) -> Result<(), Error> {
        let Ok(meta) = self.metadata(MetadataRead::Strict) else {
            return Ok(());
        };
        let Some(Value::Str(remote)) = meta.value("remote") else {
            return Ok(());
        };
        if !self.is_origin_chosen(OsStr::new(remote))? {
            return Ok(());
        }
        self.meta_read.replace(None);
        let mut meta = Arc::unwrap_or_clone(meta).into_object();
        meta.shift_remove("remote");
        self.write_meta_object(meta)
    }

    fn write_meta_object(&self, meta: Object) -> Result<(), Error> {
        let meta = Value::from(meta);
        let text = json::write(&meta, Format::INDENTED)?;
        let path = self.dir.join(layout::META);
        let key = write_atomic_keyed(&path, text.as_bytes(), &self.settings.failpoints)?;
        if let (Some(key), Value::Object(meta)) = (key, meta) {
            *self.meta_read.borrow_mut() = Some((key, Ok(Arc::new(Metadata::from_object(*meta)))));
        }
        Ok(())
    }

    pub fn note_sync(&self, remote: &Endpoint, values: &[(&str, Value)]) {
        let mut all: Vec<(&str, Value)> = values.to_vec();
        if values.iter().any(|(key, _)| *key == "published") {
            all.push(("published_to", published_to(self, remote)));
        }
        all.push(("remote", remembered(remote)));
        all.push(("last_sync", Value::from(stamp(&self.settings.clock))));
        let _ = self.save_meta(&all);
    }

    pub fn ref_name(&self) -> Result<String, Error> {
        let name = match self.config.get("ref") {
            Some(value) if value.truthy() => beadroll_core::text::str_of(value),
            _ => DEFAULT_REF.to_owned(),
        };
        let bad = !name.starts_with("refs/")
            || ["refs/heads/", "refs/tags/", "refs/remotes/"]
                .iter()
                .any(|code| name.starts_with(code));
        let valid = || -> Result<bool, Error> {
            if name == DEFAULT_REF {
                return Ok(true);
            }
            let checked = self.settings.git.git(["check-ref-format", name.as_str()]);
            Ok(checked.run()?.success())
        };
        if bad || !valid()? {
            return Err(Error::Config(format!(
                "coordination ref {} must be a valid ref outside branches and tags",
                repr_str(&name)
            )));
        }
        Ok(name)
    }
}

pub fn remembered(remote: &Endpoint) -> Value {
    Value::from(remote.chosen().to_string_lossy().into_owned())
}

pub fn published_to(ws: &Workspace, remote: &Endpoint) -> Value {
    let top = (ws.settings.toplevel().ok().flatten()).map(|top| normalize_path(top.as_os_str()));
    let place = normalize_remote(&anchored(&remote.url, top.as_deref()), &ws.settings.cwd);
    Value::from(place.to_string_lossy().into_owned())
}

fn opaque_token(id: &str) -> bool {
    let bytes = id.as_bytes();
    (1..=100).contains(&bytes.len())
        && bytes.first().is_some_and(u8::is_ascii_alphanumeric)
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn stamp(clock: &Clock) -> String {
    let seconds = u64::try_from(clock.real_ns() / 1_000_000_000).unwrap_or(0);
    beadroll_core::time::utc_stamp(seconds)
}

pub fn relative(ws: &Workspace, path: &Path) -> String {
    path.strip_prefix(&ws.dir)
        .unwrap_or(path)
        .to_string_lossy()
        .into_owned()
}

pub fn relative_name<'a>(ws: &Workspace, path: &'a Path) -> Cow<'a, str> {
    let dir = ws.dir.as_os_str().as_bytes();
    let bytes = path.as_os_str().as_bytes();
    if let Some(rest) = bytes
        .strip_prefix(dir)
        .and_then(|rest| rest.strip_prefix(b"/"))
        && rest
            .first()
            .is_some_and(|first| !matches!(first, b'/' | b'.'))
        && !rest.ends_with(b"/")
        && !rest.ends_with(b"/.")
        && let Ok(name) = std::str::from_utf8(rest)
    {
        return Cow::Borrowed(name);
    }
    path.strip_prefix(&ws.dir).unwrap_or(path).to_string_lossy()
}
