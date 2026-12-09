use std::os::unix::ffi::OsStrExt as _;
use std::path::{Component, Path, PathBuf};

use beadroll_core::id::{EventId, is_replica_id};
use beadroll_core::journal::{self, Problem};
use beadroll_core::json::Value;
use beadroll_core::published::is_attempt_file;
use beadroll_git::IoError;

use super::{encode_events, paths};
use crate::{
    error::Error,
    fs::{
        Naming, Unflushed, check_dir_writable, dir_entries, flush_up_to, glob_ending, has_suffix,
        open_private_dir_nofollow, reject_symlink_dir, write_attempt_in_dir,
    },
    layout,
    workspace::{Workspace, WorkspaceLock},
};

#[derive(Clone, Debug, PartialEq, Eq)]
enum AttemptTargetKind {
    Pending { file: String },
    Confirmed { replica: String, file: String },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttemptTarget {
    workspace_dir: PathBuf,
    path: PathBuf,
    kind: AttemptTargetKind,
}

impl AttemptTarget {
    pub fn confirmed(ws: &Workspace, events: &[Value]) -> Result<Self, Error> {
        let first = events.first().ok_or_else(|| {
            Error::Validation("an attempt must contain at least one event".to_owned())
        })?;
        let replica = first
            .get("replica")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if !is_replica_id(replica) {
            return Err(Error::Identity(format!(
                "replica id {replica:?} is not eight lowercase hex digits"
            )));
        }
        let id = first.get("id").and_then(Value::as_str).unwrap_or_default();
        if EventId::parse(id).is_none() {
            return Err(Error::Validation(format!(
                "attempt id {id:?} is not a canonical attempt identifier"
            )));
        }
        let file = format!("{id}.json");
        if !events
            .iter()
            .all(|event| event.get("replica").and_then(Value::as_str) == Some(replica))
        {
            return Err(Error::Validation(format!(
                "attempt events must all belong to replica {replica}"
            )));
        }
        let path = ws.events_dir.join(replica).join(layout::CLAIMS).join(&file);
        Ok(Self {
            workspace_dir: ws.dir.clone(),
            path,
            kind: AttemptTargetKind::Confirmed {
                replica: replica.to_owned(),
                file,
            },
        })
    }

    pub fn pending(ws: &Workspace, events: &[Value]) -> Result<(Self, PathBuf), Error> {
        let id = events
            .first()
            .and_then(|event| event.get("id"))
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .ok_or_else(|| {
                Error::Validation("an attempt whose first event has no id".to_owned())
            })?;
        if EventId::parse(id).is_none() {
            return Err(Error::Validation(format!(
                "attempt id {id:?} is not a canonical attempt identifier"
            )));
        }
        let file = format!("{id}.json");
        let folder = pending_dir(ws);
        let receipt = folder.join(format!("{id}.command"));
        let target = Self {
            workspace_dir: ws.dir.clone(),
            path: folder.join(&file),
            kind: AttemptTargetKind::Pending { file },
        };
        Ok((target, receipt))
    }

    pub fn parse(ws: &Workspace, path: &Path) -> Result<Self, Error> {
        let invalid = || {
            Error::Validation(format!(
                "{} is not a canonical attempt path",
                path.display()
            ))
        };
        let pending = pending_dir(ws);
        if let Ok(rel) = path.strip_prefix(&pending) {
            let mut parts = rel.components();
            let Some(Component::Normal(file)) = parts.next() else {
                return Err(invalid());
            };
            let Some(file) = file.to_str().filter(|name| is_attempt_file(name)) else {
                return Err(invalid());
            };
            if parts.next().is_some() {
                return Err(invalid());
            }
            return Ok(Self {
                workspace_dir: ws.dir.clone(),
                path: path.to_path_buf(),
                kind: AttemptTargetKind::Pending {
                    file: file.to_owned(),
                },
            });
        }
        let Ok(rel) = path.strip_prefix(&ws.events_dir) else {
            return Err(invalid());
        };
        let components: Vec<&str> = rel
            .components()
            .map(|part| match part {
                Component::Normal(name) => name.to_str(),
                _ => None,
            })
            .collect::<Option<Vec<_>>>()
            .ok_or_else(invalid)?;
        let [machine, claims, file] = components.as_slice() else {
            return Err(invalid());
        };
        if !is_replica_id(machine) {
            return Err(Error::Identity(format!(
                "replica id {machine:?} is not eight lowercase hex digits"
            )));
        }
        if *claims != layout::CLAIMS || !is_attempt_file(file) {
            return Err(invalid());
        }
        Ok(Self {
            workspace_dir: ws.dir.clone(),
            path: path.to_path_buf(),
            kind: AttemptTargetKind::Confirmed {
                replica: (*machine).to_owned(),
                file: (*file).to_owned(),
            },
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn into_path(self) -> PathBuf {
        self.path
    }

    pub fn replica(&self) -> Option<&str> {
        match &self.kind {
            AttemptTargetKind::Confirmed { replica, .. } => Some(replica.as_str()),
            AttemptTargetKind::Pending { .. } => None,
        }
    }

    pub fn check(&self, ws: &Workspace) -> Result<CheckedAttemptTarget, Error> {
        if ws.dir != self.workspace_dir {
            return Err(Error::Validation(format!(
                "{} does not belong to workspace {}",
                self.path.display(),
                ws.dir.display()
            )));
        }
        match &self.kind {
            AttemptTargetKind::Pending { .. } => {
                paths::check_pending_attempt_path(ws, &self.path)?;
            }
            AttemptTargetKind::Confirmed { replica, file } => {
                paths::check_confirmed_attempt_path(ws, replica, file, &self.path)?;
            }
        }
        Ok(CheckedAttemptTarget {
            workspace_dir: self.workspace_dir.clone(),
            path: self.path.clone(),
            kind: self.kind.clone(),
        })
    }
}

impl AsRef<Path> for AttemptTarget {
    fn as_ref(&self) -> &Path {
        &self.path
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckedAttemptTarget {
    workspace_dir: PathBuf,
    path: PathBuf,
    kind: AttemptTargetKind,
}

impl CheckedAttemptTarget {
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn into_path(self) -> PathBuf {
        self.path
    }

    fn write_with(
        &self,
        ws: &Workspace,
        events: &[Value],
        naming: Naming<'_>,
    ) -> Result<(), Error> {
        if ws.dir != self.workspace_dir {
            return Err(Error::Validation(format!(
                "{} does not belong to workspace {}",
                self.path.display(),
                ws.dir.display()
            )));
        }
        let data = encode_events(events)?;
        let failpoints = &ws.settings.failpoints;
        let (hops, file): (Vec<&str>, &str) = match &self.kind {
            AttemptTargetKind::Pending { file } => (vec![layout::PENDING], file.as_str()),
            AttemptTargetKind::Confirmed { replica, file } => (
                vec![layout::EVENTS, replica.as_str(), layout::CLAIMS],
                file.as_str(),
            ),
        };
        let (parent_fd, parent_path) = open_private_dir_nofollow(&ws.dir, &hops, failpoints)?;
        if matches!(naming, Naming::Now) && first_claim(&parent_path, &self.path) {
            flush_up_to(&parent_path, &ws.settings.home()?, failpoints)?;
        }
        write_attempt_in_dir(&parent_fd, &parent_path, file, &data, naming, failpoints)?;
        ws.forget_claims(&self.path);
        Ok(())
    }

    pub fn write(&self, ws: &Workspace, events: &[Value]) -> Result<(), Error> {
        self.write_with(ws, events, Naming::Now)
    }

    pub fn write_unflushed(
        &self,
        ws: &Workspace,
        events: &[Value],
        unflushed: &mut Unflushed,
    ) -> Result<(), Error> {
        self.write_with(ws, events, Naming::Batch(unflushed))
    }
}

impl AsRef<Path> for CheckedAttemptTarget {
    fn as_ref(&self) -> &Path {
        &self.path
    }
}

pub fn validated_attempt_path(ws: &Workspace, events: &[Value]) -> Result<AttemptTarget, Error> {
    AttemptTarget::confirmed(ws, events)
}

pub fn write_attempt_file(ws: &Workspace, path: &Path, events: &[Value]) -> Result<(), Error> {
    AttemptTarget::parse(ws, path)?.check(ws)?.write(ws, events)
}

fn first_claim(claims: &Path, path: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(claims) else {
        return true;
    };
    !entries.filter_map(Result::ok).any(|entry| {
        let other = entry.path();
        other.as_os_str().as_bytes().ends_with(b".json") && other != path
    })
}

pub fn pending_dir(ws: &Workspace) -> PathBuf {
    ws.dir.join(layout::PENDING)
}

pub fn ensure_pending_writable(ws: &Workspace) -> Result<(), Error> {
    check_dir_writable(&pending_dir(ws))
}

pub fn pending_files(ws: &Workspace) -> Result<Vec<PathBuf>, Error> {
    let dir = pending_dir(ws);
    reject_symlink_dir(&dir)?;
    Ok(dir_entries(&dir)?
        .into_iter()
        .filter(|path| has_suffix(path, ".json"))
        .collect())
}

pub fn receipt_files(ws: &Workspace) -> Result<Vec<PathBuf>, Error> {
    let dir = pending_dir(ws);
    reject_symlink_dir(&dir)?;
    Ok(dir_entries(&dir)?
        .into_iter()
        .filter(|path| has_suffix(path, ".command"))
        .collect())
}

pub fn pending_paths(ws: &Workspace, events: &[Value]) -> Option<(PathBuf, PathBuf)> {
    let id = events
        .first()?
        .get("id")?
        .as_str()
        .filter(|id| !id.is_empty())?;
    let folder = pending_dir(ws);
    Some((
        folder.join(format!("{id}.json")),
        folder.join(format!("{id}.command")),
    ))
}

pub fn read_attempt(path: &Path, problems: Option<&mut Vec<Problem>>) -> Vec<Value> {
    attempt_events(path, std::fs::read(path).ok().as_deref(), problems)
}

fn attempt_events(
    path: &Path,
    data: Option<&[u8]>,
    problems: Option<&mut Vec<Problem>>,
) -> Vec<Value> {
    let origin = path.display().to_string();
    match data {
        Some(data) => journal::read_attempt(data, &origin, problems),
        None => {
            if let Some(problems) = problems {
                problems.push(unreadable_attempt(origin));
            }
            Vec::new()
        }
    }
}

pub(super) fn unreadable_attempt(origin: String) -> Problem {
    Problem {
        event: None,
        origin,
        problem: "attempt file is unreadable".to_owned(),
    }
}

pub struct PendingLoaded {
    pub listed: Vec<PathBuf>,
    pub attempts: Vec<Vec<Value>>,
}

pub fn load_pending(ws: &Workspace) -> Result<Vec<Vec<Value>>, Error> {
    let dir = pending_dir(ws);
    reject_symlink_dir(&dir)?;
    let listed = glob_ending(&dir, ".json");
    let mut attempts = Vec::new();
    ws.settings.failpoints.hit("pending.after-list");
    for path in &listed {
        let Ok(data) = std::fs::read(path) else {
            continue;
        };
        let events = journal::read_attempt(&data, &path.display().to_string(), None);
        if !events.is_empty() {
            attempts.push(events);
        }
    }
    Ok(attempts)
}

pub fn load_pending_files(ws: &Workspace) -> Result<PendingLoaded, Error> {
    let mut attempts = Vec::new();
    let listed = load_pending_files_into(ws, &mut attempts)?;
    Ok(PendingLoaded { listed, attempts })
}

pub fn load_pending_files_into(
    ws: &Workspace,
    attempts: &mut Vec<Vec<Value>>,
) -> Result<Vec<PathBuf>, Error> {
    let listed = pending_files(ws)?;
    ws.settings.failpoints.hit("pending.after-list");
    for path in &listed {
        let data = match std::fs::read(path) {
            Ok(data) => data,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(IoError::at(&error, path).into()),
        };
        let events = journal::read_attempt(&data, &path.display().to_string(), None);
        if !events.is_empty() {
            attempts.push(events);
        }
    }
    Ok(listed)
}

pub fn sweep_pending(lock: &WorkspaceLock<'_>) -> Result<Vec<Vec<Value>>, Error> {
    let ws = lock.workspace();
    let mut out = Vec::new();
    let listed = pending_files(ws)?;
    ws.settings.failpoints.hit("pending.after-list");
    for path in listed {
        let data = match std::fs::read(&path) {
            Ok(data) => data,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(IoError::at(&error, &path).into()),
        };
        let events = journal::read_attempt(&data, &path.display().to_string(), None);
        if !events.is_empty() {
            out.push(events);
        } else {
            drop_unlanded(&path)?;
        }
    }
    Ok(out)
}

pub fn drop_unlanded(pending: &Path) -> Result<(), Error> {
    remove(&pending.with_extension("command"))?;
    remove(pending)
}

pub fn remove(path: &Path) -> Result<(), Error> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(IoError::at(&error, path).into()),
    }
}
