//! On-disk journals: local append-only segments, shared attempt files, local pending attempts and
//! the state they replay into.

use std::borrow::Borrow;
use std::fs::OpenOptions;
use std::io::{self, Read as _, Seek as _, SeekFrom, Write as _};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use beadroll_core::journal::{self, Journal, Problem};
use beadroll_core::json::{self, Format, Value};
use beadroll_core::state::{KeySpace, State};
use beadroll_core::text::parse_integer;
use beadroll_git::IoError;

use crate::{
    FileMode,
    error::Error,
    failpoint::{Fired, kill_self},
    fs::{
        Unflushed, content_sum, dir_entries, flush_parent, flush_up_to, fsync, glob_ending,
        has_suffix, private_dirs, read, read_keyed, write_atomic, write_atomic_unflushed,
    },
    layout,
    listing::Stamp,
    memo::FileKey,
    workspace::{Workspace, WorkspaceLock},
};

/// Whether a journal read also computes file content sums.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ContentSums {
    /// Only the events.
    Skip,
    /// Each file's content sum too, which a projection records.
    Compute,
}

/// Every segment of every journal in the store, journal by journal, in name order.
pub fn segment_files(ws: &Workspace) -> Result<Vec<PathBuf>, Error> {
    let mut out = Vec::new();
    for folder in dir_entries(&ws.events_dir)? {
        if folder.is_dir() {
            out.extend(
                dir_entries(&folder)?
                    .into_iter()
                    .filter(|p| has_suffix(p, ".jsonl")),
            );
        }
    }
    Ok(out)
}

/// Every accepted attempt file in the store (`events/<machine>/claims/<id>.json`), in name
/// order. Reuse names only while their directories keep their identity.
pub fn claim_files(ws: &Workspace) -> Result<Arc<[PathBuf]>, Error> {
    ws.claims.borrow_mut().files(&ws.events_dir)
}

/// [`claim_files`], listed once whatever records may build on them have been read: an attempt file
/// is in place before any record built on it is appended. Under the store lock the names this
/// phase listed stand, since no other bead process can add to them and bead's own writes forget
/// them; without it every directory is read again, since one that gained a file within one tick of
/// an earlier listing keeps its identity (X13). With the names, the identity each claims directory
/// had when it was listed, which says later whether a file was written in any of them since
/// (roll-lqjj.37).
pub(crate) fn claim_files_afresh(ws: &Workspace) -> Result<(Arc<[PathBuf]>, Option<Stamp>), Error> {
    let mut claims = ws.claims.borrow_mut();
    let files = if ws.holding() {
        claims.files(&ws.events_dir)?
    } else {
        claims.files_afresh(&ws.events_dir)?
    };
    Ok((files, claims.stamp()))
}

/// The identity of each of `files`, accepted attempt files: under the store lock, the one taken
/// in this phase, each file stat-ed once whoever asks (the projection, the memo's blobs); without
/// it, each stat-ed now. A directory's identity never vouches for its files (roll-lqjj.12), and
/// what bead writes is stat-ed again ([`Workspace::forget_claims`]).
pub fn claim_keys(ws: &Workspace, files: &Arc<[PathBuf]>) -> Arc<[Option<FileKey>]> {
    ws.claims.borrow_mut().keys(files, ws.lock_state())
}

/// The folder of this machine's ownership attempts the remote has not confirmed, each beside the
/// receipt of the command that made it.
pub fn pending_dir(ws: &Workspace) -> PathBuf {
    ws.dir.join(layout::PENDING)
}

/// This machine's own ownership attempts the remote has not confirmed. Never read as events.
pub fn pending_files(ws: &Workspace) -> Vec<PathBuf> {
    glob_ending(&pending_dir(ws), ".json")
}

/// The receipts in [`pending_dir`]: what each command that made an attempt answered.
pub fn receipt_files(ws: &Workspace) -> Vec<PathBuf> {
    glob_ending(&pending_dir(ws), ".command")
}

/// An attempt's pending file and its command's receipt, both named after its first event's id;
/// `None` for an attempt whose first event has no id, which no file can be named after.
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

/// Where an attempt lives once it counts: one file, named after its first event, holding every
/// event that has to land with it.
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

/// Events as journal lines: compact JSON, raw UTF-8, one per line. Events given by value are let go
/// of as each is encoded, so that their lines and they are not all held at once (roll-lqjj.9).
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

/// The bytes up to the last complete record. A final record that only lacks its newline is kept,
/// read as strictly as every other record.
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

/// Drops an interrupted final write, kept beside the segment as `NAME.torn-<ns>` for diagnosis, so
/// that later appends stay readable. A segment that is empty or ends with a newline is whole, and
/// only its last byte is read: a sync repairs every segment, and their length is the history's.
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
        // an incomplete fragment, not just a missing newline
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

/// Whether the file at `path` is empty or ends with a newline, from its last byte alone; a file
/// that cannot be opened is the IO error naming it, as reading it whole would be, and anything
/// but a regular file is left to that read.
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

/// The next append target: the last segment, or a new segment once it reaches the rotation size.
/// Full segments are never modified. A nonnumeric last-segment name returns IO, and so does a new
/// segment whose name would sort before the last's (`1000000.jsonl` after `999999.jsonl`): every
/// reader takes a journal's segments in name order, so its events would be read before the ones
/// they follow, and the chain would break (roll-9lux). Only a name the readers take is a segment:
/// a bare `.jsonl` is not.
pub fn active_segment(ws: &Workspace, replica: &str) -> Result<PathBuf, Error> {
    let folder = ws.events_dir.join(replica);
    // the segments a reader takes (`segment_files`): a bare `.jsonl` is none, and a write to it
    // would be read by nobody
    let segments: Vec<PathBuf> = (glob_ending(&folder, ".jsonl").into_iter())
        .filter(|path| has_suffix(path, ".jsonl"))
        .collect();
    let Some(last) = segments.last() else {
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
    let next = folder.join(format!("{}.jsonl", next.zero_padded(6)));
    if next.file_name() <= last.file_name() {
        return Err(Error::io_message(format!(
            "{} would sort before {}, this journal's last segment, and be read before it: set \
             BEAD_ROTATE_BYTES above its {size} bytes to go on appending to it",
            next.display(),
            last.display()
        )));
    }
    Ok(next)
}

/// Appends sequential events to this machine's journal, after repairing any torn tail. Called with
/// the store lock held. An append that begins a segment, new or left empty, flushes the journal's
/// directory before writing to it ([`flush_parent`], the failpoint `dir-flush:<part>` naming the
/// segment), so that a power loss does not take the segment back with what it holds, and a flush
/// that fails or never ran leaves it empty for the next append to flush again. The journal's first
/// segment flushes every directory up to `BEAD_HOME`'s own entry ([`flush_up_to`]): the machine's,
/// the events directory, the workspace's, `BEAD_HOME`, which holds the identity the records carry,
/// and the one that holds `BEAD_HOME`. With the
/// `append.mid` failpoint set, the first half of the line is written and flushed before it is
/// passed (`torn-sigkill` fsyncs that half and dies there).
pub fn append_events(
    ws: &Workspace,
    replica: &str,
    events: impl IntoIterator<Item = impl Borrow<Value>>,
) -> Result<(), Error> {
    let folder = ws.events_dir.join(replica);
    let segments = glob_ending(&folder, ".jsonl");
    for segment in &segments {
        repair_tail(ws, segment)?;
    }
    let path = active_segment(ws, replica)?;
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
    // Seek to the end before writing so Darwin checks the file-size limit against the correct
    // descriptor offset.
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

/// Appends `more` to the segment at `path`, which is there: what another machine's published copy
/// has beyond ours, at a merge (roll-lqjj.2). Like bead's own records it is appended, never
/// rewritten whole, so that the segment stays the file a projection was made from, and a
/// projection takes in these lines alone. A reader of a segment skips a last line not yet whole,
/// and a merge cuts one an interrupted append left before it reads ([`repair_tail`]).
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

/// Writes an attempt of this machine's accepted here, `events/<machine>/claims/<id>.json`, whole,
/// its directory flushed after it: a reader sees all of it or none of it, and once it returns a
/// power loss leaves it there. The machine's first accepted claim in the workspace (no other in
/// its directory) first flushes every directory up to `BEAD_HOME`'s own entry ([`flush_up_to`]),
/// as its first segment does, and a failure there leaves no claim for the next to count as first:
/// a claim, which offline has no copy on the remote, is never recorded under an identity or in a
/// directory a power loss could take back. The attempt names listed in this phase
/// are forgotten, since a directory that gains a file within one tick of its listing keeps its
/// identity, and so is the identity taken of the file ([`Workspace::forget_claims`]).
pub fn write_attempt_file(ws: &Workspace, path: &Path, events: &[Value]) -> Result<(), Error> {
    let data = encode_events(events)?;
    let failpoints = &ws.settings.failpoints;
    let claims = path.parent();
    let first = claims.is_some_and(|claims| first_claim(claims, path));
    // before the claim, as a first segment's before its first record: a chain flush that fails
    // leaves no claim, so the next is a first claim still and flushes the chain again
    if let Some(claims) = claims.filter(|_| first) {
        private_dirs(claims, failpoints)?;
        flush_up_to(claims, &ws.settings.home()?, failpoints)?;
    }
    write_atomic(path, &data, FileMode::Private, failpoints)?;
    ws.forget_claims(path);
    Ok(())
}

/// Whether `claims` holds no attempt but the one at `path`, the machine's first claim there. The
/// listing stops at the first other attempt it meets, so a claim costs no more than the first few
/// entries however many claims the machine has; a directory that is not there or cannot be read
/// holds none, which costs at most a flush of the directories above it.
fn first_claim(claims: &Path, path: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(claims) else {
        return true;
    };
    !entries.filter_map(Result::ok).any(|entry| {
        let other = entry.path();
        other.as_os_str().as_bytes().ends_with(b".json") && other != path
    })
}

/// [`write_attempt_file`], the flush of its directory left to `unflushed`: a pending attempt,
/// flushed into `pending/` at once with its receipt.
pub fn write_attempt_file_unflushed(
    ws: &Workspace,
    path: &Path,
    events: &[Value],
    unflushed: &mut Unflushed,
) -> Result<(), Error> {
    let data = encode_events(events)?;
    write_atomic_unflushed(path, &data, unflushed, &ws.settings.failpoints)?;
    ws.forget_claims(path);
    Ok(())
}

/// The events of the attempt file at `path`, as replay reads them: an unreadable file, or any bad
/// line, empties it, reported in `problems`.
pub fn read_attempt(path: &Path, problems: Option<&mut Vec<Problem>>) -> Vec<Value> {
    attempt_events(path, std::fs::read(path).ok().as_deref(), problems)
}

/// The events of the attempt file at `path` whose bytes are `data` (`None`: it could not be read),
/// as [`read_attempt`] reads them.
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

/// What replay reports of an attempt file at `origin` that could not be read.
fn unreadable_attempt(origin: String) -> Problem {
    Problem {
        event: None,
        origin,
        problem: "attempt file is unreadable".to_owned(),
    }
}

/// Every event the store holds: the segments, then the accepted attempt files, settled.
pub fn load_journal(ws: &Workspace) -> Result<Journal, Error> {
    let segments = segment_files(ws)?;
    ws.settings.failpoints.hit("journal.after-enumerate");
    Ok(load_listed(ws, &segments, ContentSums::Skip)?.journal)
}

/// What [`load_listed`] read.
pub(crate) struct Loaded {
    /// The journal, settled.
    pub(crate) journal: Journal,
    /// Whether every segment ended with a whole line.
    pub(crate) whole: bool,
    /// Each segment's identity as it was read, and the sum of its bytes when they were summed.
    pub(crate) segments: Vec<(Option<FileKey>, Option<[u8; 16]>)>,
    /// The accepted attempt files, listed once the segments were read, each with its identity as
    /// it was read (`None` when it could not be) and the sum of its bytes when they were summed.
    pub(crate) attempts: Vec<(PathBuf, Option<FileKey>, Option<[u8; 16]>)>,
    /// The listing they are of, which the phase keeps, and the identity each claims directory had
    /// when it was listed (roll-lqjj.37).
    pub(crate) listing: (Arc<[PathBuf]>, Option<Stamp>),
}

/// The journal of `segments`, then of the accepted attempt files, listed once the segments are
/// read ([`claim_files_afresh`]): an attempt file is in place before any record built on it is
/// appended. Each file's identity is the one it had as it was read; with `summed`, so is the sum of
/// each file's bytes.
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
        attempts.push((path.clone(), key, sum));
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

/// The attempt's bytes and file identity. Keep the error kind so replay can distinguish a
/// failure to allocate its buffer from damage to the attempt.
pub(crate) fn read_accepted(ws: &Workspace, path: &Path) -> io::Result<(Vec<u8>, Option<FileKey>)> {
    if let Some(Fired::Errno(errno)) = ws.settings.failpoints.hit("journal.read-attempt") {
        return Err(io::Error::from_raw_os_error(errno));
    }
    read_keyed(path)
}

/// The name of `path`'s ancestor `up` levels above it (1: its folder).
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

/// This machine's unconfirmed attempts, each a list of events. Strictly read-only: files that
/// vanished or cannot be read are skipped, and junk files are left untouched, even if this process
/// holds the store lock. Locked settlement sweeps through [`sweep_pending`].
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

/// This machine's unconfirmed attempts while holding the store lock. A pending file that cannot be
/// read is an IO error rather than junk (it may be an accepted attempt whose receipt a retry
/// needs); one that reads as no attempt is swept with its receipt ([`drop_unlanded`]).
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

/// Removes an attempt that will never land (refused, fenced off, never pushed, or no attempt at
/// all): its receipt, then its pending file at `pending`. The pending file is what
/// [`sweep_pending`] finds whoever runs it, so a crash or failure between the two leaves an attempt
/// the next sweep settles again, never a receipt with no pending file, which no sweep sees and only
/// its own actor's next command retires. An attempt the remote accepted is cleaned up the other
/// way round: its receipt goes last, so that a retry still recognises it.
pub fn drop_unlanded(pending: &Path) -> Result<(), Error> {
    remove(&pending.with_extension("command"))?;
    remove(pending)
}

/// Removes `path`; absence succeeds and any other failure returns IO naming the path.
pub fn remove(path: &Path) -> Result<(), Error> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(IoError::at(&error, path).into()),
    }
}

/// Why the store's state could not be had: a file could not be read, or a renamed copy found every
/// free key taken.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ViewError {
    /// The store could not be read.
    #[error("{0}")]
    Store(#[from] Error),
    /// Replay ran out of keys (`KEY_SPACE`).
    #[error("{0}")]
    KeySpace(#[from] KeySpace),
}

/// Current state as this machine should see it: confirmed events, with this machine's own
/// unconfirmed ownership attempts listed on their issues but counting for nothing.
pub fn view(ws: &Workspace) -> Result<State, ViewError> {
    let state = crate::projection::state(ws)?;
    pending_listed(ws, state)
}

/// [`view`], its issues' texts there (roll-lqjj.6): for a command that prints none of them, or
/// reads in those it does (`read_texts`).
pub fn view_outline(ws: &Workspace) -> Result<State, ViewError> {
    let state = crate::projection::outline(ws)?;
    pending_listed(ws, state)
}

/// `state` with this machine's own unconfirmed ownership attempts listed on their issues: what
/// [`view`] makes of the state of the store's journal, given that state.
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

    /// Events given by value, to be let go of as they are encoded (roll-lqjj.9), make the lines
    /// the same events given by reference make.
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

    /// A segment is whole when it is empty or ends with a newline, which its last byte says; any
    /// other file is read whole, a directory included, and one that is not there is the IO error
    /// naming it, as that read's is.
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

    /// A workspace with an empty pending directory under the test's temporary home.
    fn pending_workspace(home: &Path) -> Workspace {
        let settings = Arc::new(crate::Settings::at_home(home, None));
        let ws = Workspace::new(settings, "store", None, None, Object::new()).unwrap();
        std::fs::create_dir_all(pending_dir(&ws)).unwrap();
        ws
    }

    /// AW15. Under the same lock a reader skips an unreadable attempt and a sweep reports
    /// its read error, preserving the attempt and its receipt for recovery.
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

    /// A read leaves malformed pending data alone. A sweep removes its receipt first so a
    /// failure to remove the receipt leaves the attempt available for the next sweep.
    #[test]
    fn load_pending_stays_read_only_and_sweep_removes_receipt_before_junk_attempt() {
        let home = tempfile::tempdir().unwrap();
        let ws = pending_workspace(home.path());
        let junk = pending_dir(&ws).join("01900000-0000-7000-8000-0000000000aa.json");
        let receipt = junk.with_extension("command");
        std::fs::write(&junk, b"{").unwrap();
        // A directory at the receipt path makes `remove_file` fail portably, even as root.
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
