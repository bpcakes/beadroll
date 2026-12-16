mod lock;
mod remote;

use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::layout;
use beadroll_core::board::is_valid_board_workspace;
use beadroll_core::configuration::Configuration;
use beadroll_core::json::{self, Format, Object, Value};
use beadroll_core::metadata::Metadata;
use beadroll_core::text::repr_str;
use beadroll_git::normalize_remote;

use crate::discover::anchored;
use crate::error::Error;
use crate::fs::{Unreadable, read_json_keyed, write_atomic_keyed};
use crate::journal::paths::UnrelatedFiles;
use crate::listing::Claims;
use crate::memo::FileKey;
use crate::settings::{Clock, Settings, normalize_path};

pub use lock::WorkspaceLock;
pub(crate) use remote::configured_url;
pub use remote::{Endpoint, NonEmptyUrl, RemoteSource};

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
pub(crate) enum WorkspaceKind {
    Tracker,
    Board,
}

pub(crate) const DEFAULT_REF: &str = "refs/beads/journal";
pub const REMOTE_REF: &str = "refs/beads/remote";

#[derive(Debug)]
pub struct Workspace {
    pub id: String,
    pub name: Option<OsString>,
    pub origin: Option<OsString>,
    pub origin_push: bool,
    pub config: Configuration,
    pub derived: Option<String>,
    pub dir: PathBuf,
    pub events_dir: PathBuf,
    pub settings: Arc<Settings>,
    pub(crate) kind: WorkspaceKind,
    holding: Cell<LockState>,
    command: Cell<CommandState>,
    pub(crate) claims: RefCell<Claims>,
    pub(crate) unrelated_segments: RefCell<UnrelatedFiles>,
    meta_read: RefCell<Option<(FileKey, MetaRead)>>,
}

type MetaRead = Result<Arc<Metadata>, String>;

#[derive(Clone, Debug, PartialEq)]
pub struct SyncMeta {
    published_to: Value,
    remembered_remote: Option<Value>,
}

impl SyncMeta {
    pub fn published_to(&self) -> &Value {
        &self.published_to
    }
}

impl Workspace {
    pub fn new(
        settings: Arc<Settings>,
        id: &str,
        name: Option<OsString>,
        origin: Option<OsString>,
        config: Configuration,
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
            kind: WorkspaceKind::Tracker,
            holding: Cell::new(LockState::Unlocked),
            command: Cell::new(CommandState::NEW),
            claims: RefCell::new(Claims::default()),
            unrelated_segments: RefCell::new(UnrelatedFiles::default()),
            meta_read: RefCell::new(None),
        })
    }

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
            holding: Cell::new(LockState::Unlocked),
            command: Cell::new(CommandState::NEW),
            claims: RefCell::new(Claims::default()),
            unrelated_segments: RefCell::new(UnrelatedFiles::default()),
            meta_read: RefCell::new(None),
        })
    }

    pub(crate) fn holding(&self) -> bool {
        self.holding.get() == LockState::Locked
    }

    pub(crate) fn lock_state(&self) -> LockState {
        self.holding.get()
    }

    pub(crate) fn enter_guarded_lock(&self) {
        self.holding.set(LockState::Locked);
        *self.claims.borrow_mut() = Claims::default();
        self.unrelated_segments.borrow_mut().clear();
    }

    pub(crate) fn leave_guarded_lock(&self) {
        self.holding.set(LockState::Unlocked);
        *self.claims.borrow_mut() = Claims::default();
        self.unrelated_segments.borrow_mut().clear();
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

    pub fn resolve_sync_meta(&self, remote: &Endpoint) -> Result<SyncMeta, Error> {
        let is_origin = self.is_origin_chosen(remote.chosen())?;
        Ok(SyncMeta {
            published_to: published_to_checked(self, remote)?,
            remembered_remote: (!is_origin).then(|| remembered(remote)),
        })
    }

    pub fn record_sync_meta(&self, sync_meta: &SyncMeta, values: &[(&str, Value)]) {
        let mut meta = match self.metadata(MetadataRead::Strict) {
            Ok(meta) => {
                self.meta_read.replace(None);
                Arc::unwrap_or_clone(meta).into_object()
            }
            Err(_) => Object::new(),
        };
        let mut wrote_published = false;
        for (key, value) in values {
            if *key == "published" {
                wrote_published = true;
            }
            if value.truthy() || (*key == "published" && matches!(value, Value::Object(_))) {
                meta.insert((*key).to_owned(), value.clone());
            } else if matches!(value, Value::Null) {
                meta.shift_remove(*key);
            }
        }
        if wrote_published && !values.iter().any(|(key, _)| *key == "published_to") {
            meta.insert("published_to".to_owned(), sync_meta.published_to.clone());
        }
        match &sync_meta.remembered_remote {
            Some(remote) if remote.truthy() => {
                meta.insert("remote".to_owned(), remote.clone());
            }
            _ => {
                meta.shift_remove("remote");
            }
        }
        meta.insert(
            "last_sync".to_owned(),
            Value::from(stamp(&self.settings.clock)),
        );
        let _ = self.write_meta_object(meta);
    }

    pub fn ref_name(&self) -> Result<String, Error> {
        let name = self.config.ref_name().unwrap_or(DEFAULT_REF).to_owned();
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

fn published_to_with_top(ws: &Workspace, remote: &Endpoint, top: Option<PathBuf>) -> Value {
    let top = top.map(|top| normalize_path(top.as_os_str()));
    let place = normalize_remote(&anchored(&remote.url, top.as_deref()), &ws.settings.cwd);
    Value::from(place.to_string_lossy().into_owned())
}

pub fn published_to_checked(ws: &Workspace, remote: &Endpoint) -> Result<Value, Error> {
    let top = match ws.settings.toplevel() {
        Ok(top) => top,
        Err(error @ (beadroll_git::Error::Cancelled | beadroll_git::Error::DeadlineExceeded)) => {
            return Err(error.into());
        }
        Err(_) => None,
    };
    Ok(published_to_with_top(ws, remote, top))
}

pub fn published_to(ws: &Workspace, remote: &Endpoint) -> Value {
    published_to_with_top(ws, remote, ws.settings.toplevel().ok().flatten())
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

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::time::{Duration, Instant};

    use beadroll_git::{Cancel, Deadline};

    use super::*;

    #[test]
    fn resolve_sync_meta_propagates_cancellation_and_deadline_for_origin() {
        let dir = tempfile::tempdir().unwrap();
        let vars = BTreeMap::from([(
            OsString::from("BEAD_HOME"),
            dir.path().join("home").into_os_string(),
        )]);
        let base = Settings::from_process(
            vars,
            Some(dir.path().to_path_buf()),
            dir.path().as_os_str().to_owned(),
            dir.path().to_path_buf(),
            &|_| None,
        )
        .unwrap();
        let origin = Endpoint {
            url: NonEmptyUrl::new("../origin.git").unwrap(),
            own_push_url: false,
            name: Some(OsString::from("origin")),
        };

        let cancel = Arc::new(Cancel::new().unwrap());
        cancel.cancel();
        let mut cancelled = base.clone();
        cancelled.git = cancelled.git.with_deadline(Deadline::Never, cancel);
        let ws = Workspace::new(
            Arc::new(cancelled),
            "ws-cancel",
            None,
            Some(OsString::from("../origin.git")),
            Configuration::default(),
        )
        .unwrap();
        assert!(matches!(
            ws.resolve_sync_meta(&origin),
            Err(Error::Cancelled)
        ));

        let mut expired = base;
        expired.git = expired.git.with_deadline(
            Deadline::At(Instant::now() - Duration::from_secs(1)),
            Arc::new(Cancel::new().unwrap()),
        );
        let ws = Workspace::new(
            Arc::new(expired),
            "ws-expired",
            None,
            Some(OsString::from("../origin.git")),
            Configuration::default(),
        )
        .unwrap();
        assert!(matches!(ws.resolve_sync_meta(&origin), Err(Error::Timeout)));
    }
}
