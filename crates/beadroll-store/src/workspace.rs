//! One tracker's store on this machine, its checkout configuration and coordination remote.

mod lock;
mod remote;

use std::borrow::Cow;
use std::cell::{Cell, RefCell};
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
use crate::listing::Claims;
use crate::memo::FileKey;
use crate::settings::{Clock, Settings, normalize_path};

pub use lock::WorkspaceLock;
pub use remote::{Endpoint, RemoteSource};
pub(crate) use remote::{configured_url, listed_url};

/// How unreadable local metadata is handled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MetadataRead {
    /// Unreadable metadata counts as none.
    Lenient,
    /// Unreadable metadata is an error, since it records the remote last used here.
    Strict,
}

/// Whether this process has events still to publish.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PublicationState {
    /// Nothing written here waits to be published.
    Published,
    /// Events written here are not yet on the remote.
    Unpublished,
}

/// The command's durable effect is monotone; publication can be scheduled and cleared many
/// times. In particular, receipt retirement can fail after a commit but before publication is
/// scheduled. Neither axis can be inferred from the other.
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

/// Whether this process currently holds the store lock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LockState {
    /// The lock is not held: every listing and identity is taken afresh.
    Unlocked,
    /// The lock is held: what this phase listed and stat-ed holds until it ends.
    Locked,
}

/// Internal lock ownership phase separating a live [`WorkspaceLock`] guard from the external
/// compatibility setter [`Workspace::set_holding`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LockPhase {
    Unlocked,
    /// Locked via [`Workspace::lock`]: reentrant `lock()` is refused and `set_holding` cannot
    /// clear this phase while the guard is live.
    Guarded,
    /// Locked via [`Workspace::set_holding`] by a caller managing its own OS lock.
    External,
}

/// The coordination ref when the tracked configuration names none.
pub(crate) const DEFAULT_REF: &str = "refs/beads/journal";
/// Where `sync.git` keeps what it last fetched or published.
pub const REMOTE_REF: &str = "refs/beads/remote";

/// One tracker's store on this machine.
#[derive(Debug)]
pub struct Workspace {
    /// Its opaque id: the store's directory name.
    pub id: String,
    /// Its display name: the origin's last path component, else the checkout's directory.
    pub name: Option<OsString>,
    /// The checkout's origin URL, as configured: where `git push origin` goes (its first push URL,
    /// else its first URL), a relative path as written, which git reads from the top of the
    /// checkout, where bead runs it. `None` when there is none, never empty: [`Workspace::new`] takes
    /// an empty one for none.
    pub origin: Option<OsString>,
    /// Whether that is origin's own push URL (`remote.origin.pushurl`), which git pushes to as
    /// configured, without `pushInsteadOf`.
    pub origin_push: bool,
    /// The tracked configuration (`.beadroll.json`): what it says, unknown keys included.
    pub config: Object,
    /// The URL-derived id, when that is where this id came from (`adopt_published`).
    pub derived: Option<String>,
    /// The store's directory, `$BEAD_HOME/<id>`.
    pub dir: PathBuf,
    /// Its journals, `<dir>/events`.
    pub events_dir: PathBuf,
    /// The settings it was found with.
    pub settings: Arc<Settings>,
    holding: Cell<LockPhase>,
    command: Cell<CommandState>,
    pub(crate) claims: RefCell<Claims>,
    /// What `meta.json` held when this process last read or wrote it, by that file's identity.
    meta_read: RefCell<Option<(FileKey, MetaRead)>>,
}

/// `meta.json` as an object with a string remote, or what is wrong with it.
type MetaRead = Result<Arc<Metadata>, String>;

impl Workspace {
    /// The workspace `id` (an opaque token, never a path) of a checkout named `name` with `origin`
    /// (an empty one is none) and tracked configuration `config`.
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
            meta_read: RefCell::new(None),
        })
    }

    /// Whether this handle is in a locked cache phase.
    pub fn holding(&self) -> bool {
        self.lock_state() == LockState::Locked
    }

    /// The lock state recorded on this workspace handle.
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
    }

    pub(crate) fn leave_guarded_lock(&self) {
        self.holding.set(LockPhase::Unlocked);
        *self.claims.borrow_mut() = Claims::default();
    }

    /// Records whether this process holds the store lock. Entering a locked phase always clears
    /// cached attempt names and identities, even if a previous external lock did not clear
    /// `Unlocked` first. Prefer [`Workspace::lock`], which pairs this phase with the file lock;
    /// while a [`WorkspaceLock`] guard is active, this setter cannot drop its guarded state.
    pub fn set_holding(&self, holding: LockState) {
        match (self.holding.get(), holding) {
            (LockPhase::Guarded, _) => {}
            (_, LockState::Locked) => {
                self.holding.set(LockPhase::External);
                *self.claims.borrow_mut() = Claims::default();
            }
            (LockPhase::External, LockState::Unlocked) => {
                self.holding.set(LockPhase::Unlocked);
                *self.claims.borrow_mut() = Claims::default();
            }
            (LockPhase::Unlocked, LockState::Unlocked) => {}
        }
    }

    /// Forgets the attempt names listed in this phase, and the identity taken of `written`, the
    /// attempt file bead has just written: a claims directory that gains a file within one tick of
    /// the clock its times come from keeps its identity (Y01), so a write of an attempt has every
    /// directory listed again rather than trusting what the times say.
    pub fn forget_claims(&self, written: &Path) {
        self.claims.borrow_mut().forget(written);
    }

    /// Whether this process appended events the remote does not have yet.
    pub fn wrote(&self) -> bool {
        self.command.get().publication == PublicationState::Unpublished
    }

    /// Records whether this process appended events the remote does not have yet.
    pub fn set_wrote(&self, wrote: PublicationState) {
        self.command.set(self.command.get().publication(wrote));
    }

    /// Whether this workspace committed a local event or recognized this command's accepted
    /// ownership attempt, including a matching receipt from an earlier invocation.
    /// Publication may clear [`Self::wrote`], but cannot undo that effect of the command.
    pub fn committed(&self) -> bool {
        self.command.get().effect == CommitState::Committed
    }

    /// Records a successful durable write or this command's accepted receipt, retained for this
    /// workspace's lifetime so later bookkeeping cannot report the committed request as failed.
    pub fn record_commit(&self) {
        self.command.set(self.command.get().committed());
    }

    /// A tracked configuration value that is a string.
    pub fn config_str(&self, key: &str) -> Option<&str> {
        match self.config.get(key) {
            Some(Value::Str(value)) => Some(value),
            _ => None,
        }
    }

    /// What this machine last used (`meta.json`). A missing file is empty. With
    /// `MetadataRead::Strict` (for [`Workspace::remote`]), the file may be the only record of the
    /// coordination remote: one
    /// that cannot be read or parsed, or whose remote is not a string, is an error, never a
    /// silent switch to origin.
    pub fn meta(&self, metadata_read: MetadataRead) -> Result<Arc<Object>, Error> {
        self.metadata(metadata_read)
            .map(|meta| Arc::new((*meta).clone().into_object()))
    }

    /// Metadata with its published map kept as typed counts. Ordinary reads borrow only the
    /// fields they need; [`Self::meta`] retains the generic public API for compatibility.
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

    /// `meta.json` at `path`, read once a command (roll-lqjj.30): again only when the file there
    /// no longer has the identity it had when this process last read or wrote it, since bead only
    /// ever replaces it whole. Its `published` map holds an entry for every journal file. The
    /// identity need not be settled: two replacements by others within one tick, the inode reused
    /// at the same length, go unseen, a residue `docs/REVIEWING.md` §2 weighs.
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

    /// Records `values` in `meta.json`, in their order after the keys it has; empty values are
    /// skipped, and a `null` one forgets its key. A damaged file is kept for [`Workspace::remote`]
    /// to report, unless a remote is being recorded: that repairs it. Origin is never recorded: it
    /// is looked up each time.
    pub fn save_meta(&self, values: &[(&str, Value)]) -> Result<(), Error> {
        let mut meta = match self.metadata(MetadataRead::Strict) {
            Ok(meta) => {
                // let go of, so that what was read is changed rather than copied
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
            // An empty `published` map is a valid snapshot for an empty remote and must replace
            // any previous remote's counts rather than leaving them paired with the new
            // `published_to`.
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

    /// Removes a legacy `remote` entry from `meta.json` when it names origin, leaving the file
    /// untouched when no `remote` is recorded, when it names another remote, or when `meta.json`
    /// is damaged.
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

    /// Bookkeeping once the remote has accepted. It never turns a command that took effect into a
    /// failure: a full volume or a damaged `meta.json` only leaves `last_sync` behind. Published
    /// counts are saved with `published_to`, the place they were published to ([`published_to`]):
    /// counts of one remote say nothing of another the store is switched to.
    pub fn note_sync(&self, remote: &Endpoint, values: &[(&str, Value)]) {
        let mut all: Vec<(&str, Value)> = values.to_vec();
        if values.iter().any(|(key, _)| *key == "published") {
            all.push(("published_to", published_to(self, remote)));
        }
        all.push(("remote", remembered(remote)));
        all.push(("last_sync", Value::from(stamp(&self.settings.clock))));
        let _ = self.save_meta(&all);
    }

    /// The coordination ref: the tracked one, else `refs/beads/journal`. It must be a valid ref
    /// outside branches, tags and remote-tracking refs: `git check-ref-format` decides, except for
    /// the default, which is one and needs no git to say so.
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

/// What `meta.json` records of `remote`, the remote a store went through: as it was chosen, a
/// remote's name or a URL ([`Endpoint::chosen`]), which the next command reads again as it reads a
/// remote given to it (a name is looked up then).
pub fn remembered(remote: &Endpoint) -> Value {
    Value::from(remote.chosen().to_string_lossy().into_owned())
}

/// What `meta.json`'s `published_to` records of `remote`, the place one store's clones and worktrees
/// all name alike however their URLs are spelled: its URL as the workspace id reads origin's, a
/// relative path from the top of the checkout, normalised (`origin.git` and `origin.git/`, an ssh
/// and an https spelling of one repository, are one place), so that a clone's publish is never
/// another clone's unpublished work.
pub fn published_to(ws: &Workspace, remote: &Endpoint) -> Value {
    let top = (ws.settings.toplevel().ok().flatten()).map(|top| normalize_path(top.as_os_str()));
    let place = normalize_remote(&anchored(&remote.url, top.as_deref()), &ws.settings.cwd);
    Value::from(place.to_string_lossy().into_owned())
}

/// `[A-Za-z0-9][A-Za-z0-9._-]{0,99}`, whole.
fn opaque_token(id: &str) -> bool {
    let bytes = id.as_bytes();
    (1..=100).contains(&bytes.len())
        && bytes.first().is_some_and(u8::is_ascii_alphanumeric)
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// The real current time in UTC to the second for `last_sync`, unaffected by event-clock shifts
/// ([`Clock::real_ns`]).
fn stamp(clock: &Clock) -> String {
    let seconds = u64::try_from(clock.real_ns() / 1_000_000_000).unwrap_or(0);
    beadroll_core::time::utc_stamp(seconds)
}

/// The path relative to the workspace directory.
pub fn relative(ws: &Workspace, path: &Path) -> String {
    path.strip_prefix(&ws.dir)
        .unwrap_or(path)
        .to_string_lossy()
        .into_owned()
}

/// [`relative`], borrowed from `path` when it needs no copy: a path the store's own listings
/// made, which is the workspace directory, a separator and a name in UTF-8, is taken apart by its
/// bytes rather than its components, which took the unpublished count's loop over 92,000 attempt
/// files from 45 ms to 10 ms (roll-lqjj.47). Any other path is taken apart as `relative` always
/// did.
pub fn relative_name<'a>(ws: &Workspace, path: &'a Path) -> Cow<'a, str> {
    let dir = ws.dir.as_os_str().as_bytes();
    let bytes = path.as_os_str().as_bytes();
    // a name that starts with a separator or a dot, or ends in a separator or a `/.`, is one
    // `strip_prefix` would clean up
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
