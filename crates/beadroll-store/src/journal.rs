use std::borrow::Borrow;
use std::ffi::OsStr;
use std::fs::OpenOptions;
use std::io::{self, Read as _, Seek as _, SeekFrom, Write as _};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use beadroll_core::id::is_replica_id;
use beadroll_core::journal::{self, Journal, Problem, valid_segment_event_count};
use beadroll_core::json::{self, Format, Value};
use beadroll_core::published::is_segment_file;
use beadroll_core::state::{KeySpace, State};
use beadroll_core::text::parse_integer;
use beadroll_git::IoError;

use crate::{
    FileMode,
    error::Error,
    failpoint::{Fired, kill_self},
    fs::{
        EntryPresence, Unflushed, check_exact_entry, content_sum, dir_entries, flush_parent,
        flush_up_to, fsync, glob_ending, private_dirs, read, read_keyed, write_atomic,
        write_atomic_unflushed,
    },
    layout,
    listing::Stamp,
    memo::FileKey,
    workspace::{Workspace, WorkspaceLock},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ContentSums {
    Skip,
    Compute,
}

fn has_segment_name(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(is_segment_file)
}

fn is_jsonl_name(path: &Path) -> bool {
    path.file_name().is_some_and(|name| {
        let bytes = name.as_bytes();
        bytes.len() >= 6 && bytes[bytes.len() - 6..].eq_ignore_ascii_case(b".jsonl")
    })
}

fn next_recovery_segment(folder: &Path, numbered: &[PathBuf]) -> PathBuf {
    let Some(last) = numbered.last() else {
        return folder.join("000001.jsonl");
    };
    let name = last.file_name().unwrap_or_default().to_string_lossy();
    let stem = name.strip_suffix(".jsonl").unwrap_or(&name);
    parse_integer(stem)
        .and_then(|number| number.plus_one())
        .map(|next| folder.join(format!("{}.jsonl", next.zero_padded(6))))
        .filter(|next| next.file_name() > last.file_name())
        .unwrap_or_else(|| last.clone())
}

fn replica_segments(folder: &Path, replica: &str) -> Result<Vec<PathBuf>, Error> {
    let mut numbered = Vec::new();
    let mut excluded = Vec::new();
    for path in dir_entries(folder)? {
        if has_segment_name(&path) {
            numbered.push(path);
        } else if is_jsonl_name(&path) {
            excluded.push(path);
        }
    }
    for path in excluded {
        if !path.is_file() {
            continue;
        }
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        let count = valid_segment_event_count(&bytes, replica);
        if count > 0 {
            let events_word = if count == 1 { "event" } else { "events" };
            let destination = next_recovery_segment(folder, &numbered);
            return Err(Error::io_message(format!(
                "{} is not a numbered journal segment, but holds {count} journal {events_word} \
                 that will not be replayed or published; append its JSONL event lines to {} (or \
                 rename it there if it holds only journal events) and remove {} before running \
                 bead again",
                path.display(),
                destination.display(),
                path.display(),
            )));
        }
    }
    Ok(numbered)
}

fn validated_replica_folder(ws: &Workspace, replica: &str) -> Result<PathBuf, Error> {
    if !is_replica_id(replica) {
        return Err(Error::Identity(format!(
            "replica id {replica:?} is not eight lowercase hex digits"
        )));
    }
    let _ = check_exact_entry(&ws.events_dir, replica)?;
    Ok(ws.events_dir.join(replica))
}

fn check_attempt_target(ws: &Workspace, path: &Path) -> Result<(), Error> {
    let Ok(rel) = path.strip_prefix(&ws.events_dir) else {
        return Ok(());
    };
    let mut parts = rel.iter();
    let Some(machine) = parts.next().and_then(OsStr::to_str) else {
        return Ok(());
    };
    if check_exact_entry(&ws.events_dir, machine)? == EntryPresence::Absent {
        return Ok(());
    }
    let machine_dir = ws.events_dir.join(machine);
    let Some(claims) = parts.next().and_then(OsStr::to_str) else {
        return Ok(());
    };
    if check_exact_entry(&machine_dir, claims)? == EntryPresence::Absent {
        return Ok(());
    }
    if let Some(file) = parts.next().and_then(OsStr::to_str) {
        let _ = check_exact_entry(&machine_dir.join(claims), file)?;
    }
    Ok(())
}

pub fn segment_files(ws: &Workspace) -> Result<Vec<PathBuf>, Error> {
    let mut out = Vec::new();
    for folder in dir_entries(&ws.events_dir)? {
        let Some(replica) = folder.file_name().and_then(OsStr::to_str) else {
            continue;
        };
        if is_replica_id(replica) && folder.is_dir() {
            out.extend(replica_segments(&folder, replica)?);
        }
    }
    Ok(out)
}

pub fn claim_files(ws: &Workspace) -> Result<Arc<[PathBuf]>, Error> {
    ws.claims.borrow_mut().files(&ws.events_dir)
}

pub(crate) fn claim_files_afresh(ws: &Workspace) -> Result<(Arc<[PathBuf]>, Option<Stamp>), Error> {
    let mut claims = ws.claims.borrow_mut();
    let files = if ws.holding() {
        claims.files(&ws.events_dir)?
    } else {
        claims.files_afresh(&ws.events_dir)?
    };
    Ok((files, claims.stamp()))
}

pub fn claim_keys(ws: &Workspace, files: &Arc<[PathBuf]>) -> Arc<[Option<FileKey>]> {
    ws.claims.borrow_mut().keys(files, ws.lock_state())
}

pub fn pending_dir(ws: &Workspace) -> PathBuf {
    ws.dir.join(layout::PENDING)
}

pub fn pending_files(ws: &Workspace) -> Vec<PathBuf> {
    glob_ending(&pending_dir(ws), ".json")
}

pub fn receipt_files(ws: &Workspace) -> Vec<PathBuf> {
    glob_ending(&pending_dir(ws), ".command")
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

pub fn attempt_path(ws: &Workspace, events: &[Value]) -> PathBuf {
    let first = events.first();
    let member = |key: &str| {
        first
            .and_then(|e| e.get(key))
            .map(beadroll_core::text::str_of)
            .unwrap_or_default()
    };
    ws.events_dir
        .join(member("replica"))
        .join(layout::CLAIMS)
        .join(format!("{}.json", member("id")))
}

pub fn encode_events(
    events: impl IntoIterator<Item = impl Borrow<Value>>,
) -> Result<Vec<u8>, Error> {
    let mut out = Vec::new();
    for event in events {
        let line = json::write(event.borrow(), Format::COMPACT)?;
        out.extend_from_slice(line.as_bytes());
        out.push(b'\n');
    }
    Ok(out)
}

pub fn complete_prefix(data: &[u8]) -> Vec<u8> {
    if data.is_empty() || data.ends_with(b"\n") {
        return data.to_vec();
    }
    let cut = data
        .iter()
        .rposition(|b| *b == b'\n')
        .map_or(0, |at| at + 1);
    if json::parse(&data[cut..]).is_ok() {
        let mut out = data.to_vec();
        out.push(b'\n');
        out
    } else {
        data[..cut].to_vec()
    }
}

pub fn repair_tail(ws: &Workspace, path: &Path) -> Result<(), Error> {
    if ends_whole(path)? {
        return Ok(());
    }
    let data = read(path)?;
    let fixed = complete_prefix(&data);
    if fixed == data {
        return Ok(());
    }
    if !fixed.starts_with(&data) {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let torn = path.with_file_name(format!("{name}.torn-{}", ws.settings.clock.real_ns()));
        write_atomic(
            &torn,
            &data[fixed.len()..],
            FileMode::Private,
            &ws.settings.failpoints,
        )?;
    }
    write_atomic(path, &fixed, FileMode::Private, &ws.settings.failpoints)
}

fn ends_whole(path: &Path) -> Result<bool, Error> {
    let mut file = std::fs::File::open(path).map_err(|e| IoError::at(&e, path))?;
    let meta = file.metadata().map_err(|e| IoError::at(&e, path))?;
    if !meta.is_file() {
        return Ok(false);
    }
    let len = meta.len();
    if len == 0 {
        return Ok(true);
    }
    let mut last = [0u8];
    file.seek(SeekFrom::Start(len - 1))
        .and_then(|_| file.read_exact(&mut last))
        .map_err(|e| IoError::at(&e, path))?;
    Ok(last == *b"\n")
}

pub fn active_segment(ws: &Workspace, replica: &str) -> Result<PathBuf, Error> {
    let folder = validated_replica_folder(ws, replica)?;
    let segments = replica_segments(&folder, replica)?;
    active_segment_in(ws, &folder, &segments)
}

fn active_segment_in(
    ws: &Workspace,
    folder: &Path,
    segments: &[PathBuf],
) -> Result<PathBuf, Error> {
    let Some(last) = segments.last() else {
        let _ = check_exact_entry(folder, "000001.jsonl")?;
        return Ok(folder.join("000001.jsonl"));
    };
    let size = std::fs::metadata(last)
        .map_err(|e| IoError::at(&e, last))?
        .len();
    if i128::from(size) < ws.settings.rotate_bytes {
        return Ok(last.clone());
    }
    let name = last.file_name().unwrap_or_default().to_string_lossy();
    let stem = name.strip_suffix(".jsonl").unwrap_or(&name);
    let unnumbered = || {
        Error::io_message(format!(
            "{} is not a numbered journal segment; move it out of {}",
            last.display(),
            folder.display()
        ))
    };
    let next = parse_integer(stem)
        .and_then(|number| number.plus_one())
        .ok_or_else(unnumbered)?;
    let next_name = format!("{}.jsonl", next.zero_padded(6));
    let next = folder.join(&next_name);
    if next.file_name() <= last.file_name() {
        return Err(Error::io_message(format!(
            "{} would sort before {}, this journal's last segment, and be read before it: set \
             BEAD_ROTATE_BYTES above its {size} bytes to go on appending to it",
            next.display(),
            last.display()
        )));
    }
    let _ = check_exact_entry(folder, &next_name)?;
    Ok(next)
}

pub fn append_events(
    ws: &Workspace,
    replica: &str,
    events: impl IntoIterator<Item = impl Borrow<Value>>,
) -> Result<(), Error> {
    let folder = validated_replica_folder(ws, replica)?;
    let segments = replica_segments(&folder, replica)?;
    for segment in &segments {
        repair_tail(ws, segment)?;
    }
    let path = active_segment_in(ws, &folder, &segments)?;
    let failpoints = &ws.settings.failpoints;
    if let Some(parent) = path.parent() {
        private_dirs(parent, failpoints)?;
    }
    let data = encode_events(events)?;
    let mut file = OpenOptions::new()
        .append(true)
        .create(true)
        .mode(FileMode::Private.bits())
        .open(&path)
        .map_err(|e| IoError::at(&e, &path))?;
    let began = file
        .seek(SeekFrom::End(0))
        .map_err(|e| IoError::at(&e, &path))?;
    if began == 0 && segments.iter().all(|segment| *segment == path) {
        flush_up_to(&path, &ws.settings.home()?, failpoints)?;
    } else if began == 0 {
        flush_parent(&path, failpoints)?;
    }
    let mut rest: &[u8] = &data;
    if failpoints.has("append.mid") {
        let (half, after) = data.split_at(data.len() / 2);
        file.write_all(half).map_err(|e| IoError::at(&e, &path))?;
        file.flush().map_err(|e| IoError::at(&e, &path))?;
        if failpoints.hit("append.mid") == Some(Fired::TornSigkill) {
            fsync(&file, &path)?;
            kill_self();
        }
        rest = after;
    }
    file.write_all(rest).map_err(|e| IoError::at(&e, &path))?;
    fsync(&file, &path)?;
    if !data.is_empty() {
        ws.record_commit();
    }
    Ok(())
}

pub fn extend_segment(path: &Path, more: &[u8]) -> Result<(), Error> {
    let mut file = OpenOptions::new()
        .append(true)
        .open(path)
        .map_err(|e| IoError::at(&e, path))?;
    file.seek(SeekFrom::End(0))
        .map_err(|e| IoError::at(&e, path))?;
    file.write_all(more).map_err(|e| IoError::at(&e, path))?;
    fsync(&file, path)?;
    Ok(())
}

pub fn write_attempt_file(ws: &Workspace, path: &Path, events: &[Value]) -> Result<(), Error> {
    check_attempt_target(ws, path)?;
    let data = encode_events(events)?;
    let failpoints = &ws.settings.failpoints;
    let claims = path.parent();
    let first = claims.is_some_and(|claims| first_claim(claims, path));
    if let Some(claims) = claims.filter(|_| first) {
        private_dirs(claims, failpoints)?;
        flush_up_to(claims, &ws.settings.home()?, failpoints)?;
    }
    write_atomic(path, &data, FileMode::Private, failpoints)?;
    ws.forget_claims(path);
    Ok(())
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

pub fn write_attempt_file_unflushed(
    ws: &Workspace,
    path: &Path,
    events: &[Value],
    unflushed: &mut Unflushed,
) -> Result<(), Error> {
    check_attempt_target(ws, path)?;
    let data = encode_events(events)?;
    write_atomic_unflushed(path, &data, unflushed, &ws.settings.failpoints)?;
    ws.forget_claims(path);
    Ok(())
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

fn unreadable_attempt(origin: String) -> Problem {
    Problem {
        event: None,
        origin,
        problem: "attempt file is unreadable".to_owned(),
    }
}

pub fn load_journal(ws: &Workspace) -> Result<Journal, Error> {
    let segments = segment_files(ws)?;
    ws.settings.failpoints.hit("journal.after-enumerate");
    Ok(load_listed(ws, &segments, ContentSums::Skip)?.journal)
}

pub(crate) struct AttemptFile {
    pub(crate) path: PathBuf,
    pub(crate) key: Option<FileKey>,
    pub(crate) sum: Option<[u8; 16]>,
}

pub(crate) struct Loaded {
    pub(crate) journal: Journal,
    pub(crate) whole: bool,
    pub(crate) segments: Vec<(Option<FileKey>, Option<[u8; 16]>)>,
    pub(crate) attempts: Vec<AttemptFile>,
    pub(crate) listing: (Arc<[PathBuf]>, Option<Stamp>),
}

pub(crate) fn load_listed(
    ws: &Workspace,
    segments: &[PathBuf],
    summed: ContentSums,
) -> Result<Loaded, Error> {
    let mut journal = Journal::new();
    let mut whole = true;
    let mut held = Vec::with_capacity(segments.len());
    for path in segments {
        ws.settings.failpoints.hit("journal.before-read");
        let (data, key) = read_keyed(path).map_err(|e| IoError::at(&e, path))?;
        whole &= data.last().is_none_or(|last| *last == b'\n');
        held.push((
            key,
            (summed == ContentSums::Compute).then(|| content_sum(&data)),
        ));
        let origin = path.display().to_string();
        let replica = folder_name(path, 1);
        journal.add_segment(&data, &replica, &origin);
    }
    let mut attempts = Vec::new();
    let listing = claim_files_afresh(ws)?;
    for path in listing.0.iter() {
        let origin = path.display().to_string();
        let replica = folder_name(path, 2);
        let (key, sum) = match read_accepted(ws, path) {
            Ok((data, key)) => {
                journal.add_attempt(&data, &replica, &origin);
                (
                    key,
                    (summed == ContentSums::Compute).then(|| content_sum(&data)),
                )
            }
            Err(e) if e.kind() == io::ErrorKind::OutOfMemory => {
                return Err(IoError::at(&e, path).into());
            }
            Err(_) => {
                journal.report(unreadable_attempt(origin));
                (None, None)
            }
        };
        attempts.push(AttemptFile {
            path: path.clone(),
            key,
            sum,
        });
    }
    journal.settle();
    Ok(Loaded {
        journal,
        whole,
        segments: held,
        attempts,
        listing,
    })
}

pub(crate) fn read_accepted(ws: &Workspace, path: &Path) -> io::Result<(Vec<u8>, Option<FileKey>)> {
    if let Some(Fired::Errno(errno)) = ws.settings.failpoints.hit("journal.read-attempt") {
        return Err(io::Error::from_raw_os_error(errno));
    }
    read_keyed(path)
}

pub(crate) fn folder_name(path: &Path, up: usize) -> String {
    let mut at = path;
    for _ in 0..up {
        at = at.parent().unwrap_or(at);
    }
    at.file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned()
}

pub fn load_pending(ws: &Workspace) -> Result<Vec<Vec<Value>>, Error> {
    let mut out = Vec::new();
    let listed = pending_files(ws);
    ws.settings.failpoints.hit("pending.after-list");
    for path in listed {
        let Ok(data) = std::fs::read(&path) else {
            continue;
        };
        let events = journal::read_attempt(&data, &path.display().to_string(), None);
        if !events.is_empty() {
            out.push(events);
        }
    }
    Ok(out)
}

pub fn sweep_pending(lock: &WorkspaceLock<'_>) -> Result<Vec<Vec<Value>>, Error> {
    let ws = lock.workspace();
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

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ViewError {
    #[error("{0}")]
    Store(#[from] Error),
    #[error("{0}")]
    KeySpace(#[from] KeySpace),
}

pub fn view(ws: &Workspace) -> Result<State, ViewError> {
    let state = crate::projection::state(ws)?;
    pending_listed(ws, state)
}

pub fn view_outline(ws: &Workspace) -> Result<State, ViewError> {
    let state = crate::projection::outline(ws)?;
    pending_listed(ws, state)
}

pub fn pending_listed(ws: &Workspace, mut state: State) -> Result<State, ViewError> {
    ws.settings.failpoints.hit("view.before-load-pending");
    for attempt in load_pending(ws)? {
        for event in &attempt {
            state.add_unconfirmed(event);
        }
    }
    Ok(state)
}

#[cfg(test)]
mod tests {
    use super::*;

    use beadroll_core::json::Object;
    use beadroll_test_support::events::{Event, id};

    #[test]
    fn events_encode_alike_given_by_value_or_by_reference() {
        let events: Vec<Value> = (1..=3)
            .map(|n| {
                let mut event = Object::new();
                event.insert("v".into(), Value::from(1));
                event.insert("op".into(), Value::from("comment"));
                event.insert("text".into(), Value::from(format!("line {n}: \u{e9}\n")));
                Value::from(event)
            })
            .collect();
        let by_reference = encode_events(&events).unwrap();
        assert_eq!(by_reference.iter().filter(|b| **b == b'\n').count(), 3);
        assert_eq!(encode_events(events).unwrap(), by_reference);
    }

    #[test]
    fn a_segment_is_whole_by_its_last_byte() {
        let dir = tempfile::tempdir().unwrap();
        let file = |name: &str, data: &[u8]| {
            let path = dir.path().join(name);
            std::fs::write(&path, data).unwrap();
            path
        };
        assert!(ends_whole(&file("empty", b"")).unwrap());
        assert!(ends_whole(&file("whole", b"{}\n{}\n")).unwrap());
        assert!(!ends_whole(&file("torn", b"{}\n{\"v\"")).unwrap());
        assert!(!ends_whole(&file("unended", b"{}")).unwrap());
        let folder = dir.path().join("000001.jsonl");
        std::fs::create_dir(&folder).unwrap();
        assert!(!ends_whole(&folder).unwrap(), "left to the whole read");
        let missing = dir.path().join("missing");
        let read = std::fs::read(&missing).unwrap_err();
        assert_eq!(
            ends_whole(&missing).unwrap_err(),
            Error::Io(IoError::at(&read, &missing))
        );
    }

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
