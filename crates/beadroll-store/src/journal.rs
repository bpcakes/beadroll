mod attempts;
pub(crate) mod paths;
mod segments;

use std::borrow::Borrow;
use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use beadroll_core::id::{EventId, is_replica_id};
use beadroll_core::journal::Journal;
use beadroll_core::json::{self, Format, Value};
use beadroll_core::state::{KeySpace, State};
use beadroll_git::IoError;

pub use attempts::{
    AttemptTarget, CheckedAttemptTarget, PendingLoaded, drop_unlanded, ensure_pending_writable,
    load_pending, load_pending_files, load_pending_files_into, pending_dir, pending_files,
    pending_paths, read_attempt, receipt_files, remove, sweep_pending, validated_attempt_path,
    write_attempt_file,
};
pub use paths::{check_attempt_target, check_journal_destinations};
pub use segments::{active_segment, append_events, extend_segment, repair_tail};

use attempts::unreadable_attempt;

use crate::{
    error::Error,
    failpoint::Fired,
    fs::{content_sum, dir_entries, is_real_directory, read_keyed, reject_symlink_dir},
    listing::Stamp,
    memo::FileKey,
    workspace::Workspace,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ContentSums {
    Skip,
    Compute,
}

pub fn segment_files(ws: &Workspace) -> Result<Vec<PathBuf>, Error> {
    reject_symlink_dir(&ws.events_dir)?;
    let mut out = Vec::new();
    let mut seen_folders = Vec::new();
    for folder in dir_entries(&ws.events_dir)? {
        let Some(replica) = folder.file_name().and_then(OsStr::to_str) else {
            continue;
        };
        if is_replica_id(replica) && is_real_directory(&folder)? {
            out.extend(paths::replica_segments(ws, &folder)?);
            seen_folders.push(folder);
        }
    }
    ws.unrelated_segments
        .borrow_mut()
        .retain_dirs(&seen_folders);
    Ok(out)
}

pub fn claim_files(ws: &Workspace) -> Result<Arc<[PathBuf]>, Error> {
    ws.claims
        .borrow_mut()
        .files_at(&ws.events_dir, ws.settings.clock.real_ns())
}

pub(crate) fn claim_files_afresh(ws: &Workspace) -> Result<(Arc<[PathBuf]>, Option<Stamp>), Error> {
    let now_ns = ws.settings.clock.real_ns();
    let mut claims = ws.claims.borrow_mut();
    let files = if ws.holding() {
        claims.files_at(&ws.events_dir, now_ns)?
    } else {
        claims.files_afresh_at(&ws.events_dir, now_ns)?
    };
    Ok((files, claims.stamp()))
}

pub fn claim_keys(ws: &Workspace, files: &Arc<[PathBuf]>) -> Arc<[Option<FileKey>]> {
    ws.claims.borrow_mut().keys(files, ws.lock_state())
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AttemptReads {
    Lenient,
    Strict,
}

pub fn load_journal(ws: &Workspace) -> Result<Journal, Error> {
    let segments = segment_files(ws)?;
    ws.settings.failpoints.hit("journal.after-enumerate");
    let mut journal = Journal::new();
    load_listed_into(
        ws,
        &segments,
        ContentSums::Skip,
        AttemptReads::Lenient,
        &mut journal,
    )?;
    Ok(journal)
}

pub fn load_journal_strict_into(
    ws: &Workspace,
    journal: &mut Journal,
) -> Result<BTreeSet<EventId>, Error> {
    let segments = segment_files(ws)?;
    ws.settings.failpoints.hit("journal.after-enumerate");
    let meta = load_listed_into(
        ws,
        &segments,
        ContentSums::Skip,
        AttemptReads::Strict,
        journal,
    )?;
    Ok(meta.ignored_attempt_deps)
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

struct LoadedMeta {
    ignored_attempt_deps: BTreeSet<EventId>,
    whole: bool,
    segments: Vec<(Option<FileKey>, Option<[u8; 16]>)>,
    attempts: Vec<AttemptFile>,
    listing: (Arc<[PathBuf]>, Option<Stamp>),
}

pub(crate) fn load_listed(
    ws: &Workspace,
    segments: &[PathBuf],
    summed: ContentSums,
) -> Result<Loaded, Error> {
    let mut journal = Journal::new();
    let meta = load_listed_into(ws, segments, summed, AttemptReads::Lenient, &mut journal)?;
    Ok(Loaded {
        journal,
        whole: meta.whole,
        segments: meta.segments,
        attempts: meta.attempts,
        listing: meta.listing,
    })
}

fn load_listed_into(
    ws: &Workspace,
    segments: &[PathBuf],
    summed: ContentSums,
    reads: AttemptReads,
    journal: &mut Journal,
) -> Result<LoadedMeta, Error> {
    let mut ignored_attempt_deps = BTreeSet::new();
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
                match reads {
                    AttemptReads::Lenient => journal.add_attempt(&data, &replica, &origin),
                    AttemptReads::Strict => {
                        if let Some(envelopes) =
                            journal.add_attempt_collecting_unadmitted(&data, &replica, &origin)
                        {
                            ignored_attempt_deps.extend(envelopes.deps);
                        }
                    }
                }
                (
                    key,
                    (summed == ContentSums::Compute).then(|| content_sum(&data)),
                )
            }
            Err(e) if e.kind() == io::ErrorKind::OutOfMemory || reads == AttemptReads::Strict => {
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
    Ok(LoadedMeta {
        ignored_attempt_deps,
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
}
