use std::os::unix::ffi::OsStrExt as _;
use std::path::{Component, Path, PathBuf};

use beadroll_core::id::is_replica_id;
use beadroll_core::journal::{self, Problem};
use beadroll_core::json::Value;
use beadroll_core::published::is_attempt_file;
use beadroll_git::IoError;

use super::{encode_events, paths};
use crate::{
    FileMode,
    error::Error,
    fs::{
        Unflushed, dir_entries, flush_up_to, glob_ending, has_suffix, private_dirs,
        reject_symlink_dir, write_atomic, write_atomic_unflushed,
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
        let file = format!("{id}.json");
        if !is_attempt_file(&file) {
            return Err(Error::Validation(format!(
                "attempt id {id:?} is not a canonical attempt identifier"
            )));
        }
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
        let file = format!("{id}.json");
        if !is_attempt_file(&file) {
            return Err(Error::Validation(format!(
                "attempt id {id:?} is not a canonical attempt identifier"
            )));
        }
        let folder = pending_dir(ws);
        let receipt = folder.join(format!("{id}.command"));
        let target = Self {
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
        match &self.kind {
            AttemptTargetKind::Pending { .. } => {
                paths::check_pending_attempt_path(ws, &self.path)?;
            }
            AttemptTargetKind::Confirmed { replica, file } => {
                paths::check_confirmed_attempt_path(ws, replica, file, &self.path)?;
            }
        }
        Ok(CheckedAttemptTarget {
            path: self.path.clone(),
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
    path: PathBuf,
}

impl CheckedAttemptTarget {
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn into_path(self) -> PathBuf {
        self.path
    }

    pub fn write(&self, ws: &Workspace, events: &[Value]) -> Result<(), Error> {
        let data = encode_events(events)?;
        let failpoints = &ws.settings.failpoints;
        let claims = self.path.parent();
        let first = claims.is_some_and(|claims| first_claim(claims, &self.path));
        if let Some(claims) = claims.filter(|_| first) {
            private_dirs(claims, failpoints)?;
            flush_up_to(claims, &ws.settings.home()?, failpoints)?;
        }
        write_atomic(&self.path, &data, FileMode::Private, failpoints)?;
        ws.forget_claims(&self.path);
        Ok(())
    }

    pub fn write_unflushed(
        &self,
        ws: &Workspace,
        events: &[Value],
        unflushed: &mut Unflushed,
    ) -> Result<(), Error> {
        let data = encode_events(events)?;
        write_atomic_unflushed(&self.path, &data, unflushed, &ws.settings.failpoints)?;
        ws.forget_claims(&self.path);
        Ok(())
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

pub fn pending_files(ws: &Workspace) -> Vec<PathBuf> {
    let dir = pending_dir(ws);
    if !std::fs::symlink_metadata(&dir).is_ok_and(|meta| meta.file_type().is_dir()) {
        return Vec::new();
    }
    glob_ending(&dir, ".json")
}

pub fn pending_files_strict(ws: &Workspace) -> Result<Vec<PathBuf>, Error> {
    let dir = pending_dir(ws);
    reject_symlink_dir(&dir)?;
    Ok(dir_entries(&dir)?
        .into_iter()
        .filter(|path| has_suffix(path, ".json"))
        .collect())
}

pub fn receipt_files(ws: &Workspace) -> Vec<PathBuf> {
    let dir = pending_dir(ws);
    if !std::fs::symlink_metadata(&dir).is_ok_and(|meta| meta.file_type().is_dir()) {
        return Vec::new();
    }
    glob_ending(&dir, ".command")
}

pub fn receipt_files_strict(ws: &Workspace) -> Result<Vec<PathBuf>, Error> {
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
    reject_symlink_dir(&pending_dir(ws))?;
    let mut attempts = Vec::new();
    let listed = pending_files(ws);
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
    let listed = pending_files_strict(ws)?;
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
    reject_symlink_dir(&pending_dir(ws))?;
    let mut out = Vec::new();
    let listed = pending_files(ws);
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

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use beadroll_core::json::Object;
    use beadroll_test_support::events::{Event, id};

    use super::*;

    fn pending_workspace(home: &Path) -> Workspace {
        let settings = Arc::new(crate::Settings::at_home(home, None));
        let ws = Workspace::new(settings, "store", None, None, Object::new()).unwrap();
        std::fs::create_dir_all(pending_dir(&ws)).unwrap();
        ws
    }

    #[test]
    fn a_locked_read_skips_an_unreadable_pending_attempt_and_a_sweep_reports_it() {
        let home = tempfile::tempdir().unwrap();
        let ws = pending_workspace(home.path());
        let pending = pending_dir(&ws);
        let unreadable = pending.join(format!("{}.json", id(1)));
        let receipt = unreadable.with_extension("command");
        std::fs::create_dir(&unreadable).unwrap();
        std::fs::write(&receipt, b"{}").unwrap();
        let read_error = std::fs::read(&unreadable).unwrap_err();

        let valid = [Event::new(&id(2), "claim").json()];
        let (path, _) = pending_paths(&ws, &valid).unwrap();
        std::fs::write(path, encode_events(&valid).unwrap()).unwrap();

        let lock = ws.lock().unwrap();
        assert_eq!(load_pending(&ws).unwrap(), [valid]);
        assert_eq!(
            sweep_pending(&lock).unwrap_err(),
            Error::Io(IoError::at(&read_error, &unreadable))
        );
        assert!(unreadable.is_dir());
        assert_eq!(std::fs::read(receipt).unwrap(), b"{}");
    }

    #[test]
    fn load_pending_stays_read_only_and_sweep_removes_receipt_before_junk_attempt() {
        let home = tempfile::tempdir().unwrap();
        let ws = pending_workspace(home.path());
        let junk = pending_dir(&ws).join("01900000-0000-7000-8000-0000000000aa.json");
        let receipt = junk.with_extension("command");
        std::fs::write(&junk, b"{").unwrap();
        std::fs::create_dir(&receipt).unwrap();
        let lock = ws.lock().unwrap();
        assert!(load_pending(&ws).unwrap().is_empty());
        assert!(junk.exists() && receipt.is_dir());
        let error = sweep_pending(&lock).unwrap_err();
        assert_eq!(error.code(), beadroll_core::code::Code::Io);
        assert!(
            junk.exists(),
            "junk attempt must remain if removing its receipt failed"
        );
        std::fs::remove_dir(&receipt).unwrap();
        std::fs::write(&receipt, b"{}").unwrap();
        assert!(sweep_pending(&lock).unwrap().is_empty());
        assert!(!junk.exists() && !receipt.exists());
    }
}
