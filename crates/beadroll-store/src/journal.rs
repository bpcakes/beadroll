mod ahead;
mod attempts;
mod board_tail;
pub(crate) mod paths;
mod segments;
mod window;

use std::borrow::Borrow;
use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use beadroll_core::id::{EventId, ReplicaId};
use beadroll_core::journal::Journal;
use beadroll_core::json::{self, Value};
use beadroll_git::IoError;

pub use attempts::{
    AttemptPayload, AttemptTarget, CheckedAttemptTarget, PendingLoaded, drop_unlanded,
    ensure_pending_writable, load_pending, load_pending_files, load_pending_files_into,
    pending_dir, pending_files, pending_paths, read_attempt, receipt_files, remove, sweep_pending,
    validated_attempt_path, write_attempt_file,
};
pub(crate) use board_tail::MAX_TORN_SUFFIX_TRIES;
pub use board_tail::{
    BOARD_MAX_EVENT_BYTES, BoardTail, classify_board_tail, complete_board_prefix, repair_board_tail,
};
pub use paths::{check_attempt_target, check_journal_destinations};
pub(crate) use segments::{SegmentAppend, segment_ends_cleanly};
pub use segments::{active_segment, append_events, extend_segment, repair_tail};

use attempts::unreadable_attempt;

use crate::{
    error::Error,
    failpoint::Fired,
    fs::{content_sum, dir_entries, is_real_directory, read_keyed, reject_symlink_dir},
    listing::{ListingMode, Stamp},
    memo::FileKey,
    workspace::Workspace,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ContentSums {
    Skip,
    Compute,
}

fn checked_replica(text: &str) -> Result<ReplicaId, Error> {
    ReplicaId::parse(text).ok_or_else(|| {
        Error::Identity(format!(
            "replica id {text:?} is not eight lowercase hex digits"
        ))
    })
}

pub fn segment_files(ws: &Workspace) -> Result<Vec<PathBuf>, Error> {
    reject_symlink_dir(&ws.events_dir)?;
    let mut out = Vec::new();
    let mut seen_folders = Vec::new();
    for folder in dir_entries(&ws.events_dir)? {
        let Some(replica) = folder.file_name().and_then(OsStr::to_str) else {
            continue;
        };
        if ReplicaId::parse(replica).is_some() && is_real_directory(&folder)? {
            out.extend(paths::replica_segments(ws, &folder)?);
            seen_folders.push(folder);
        }
    }
    ws.unrelated_segments
        .borrow_mut()
        .retain_dirs(&seen_folders);
    Ok(out)
}

pub(crate) fn segments_for_read(ws: &Workspace) -> Result<Vec<PathBuf>, Error> {
    let files = segment_files(ws)?;
    ws.settings.failpoints.hit("journal.after-enumerate");
    Ok(files)
}

pub fn claim_files(ws: &Workspace) -> Result<Arc<[PathBuf]>, Error> {
    ws.ensure_tracker("claim_files")?;
    ws.claims.borrow_mut().list(
        &ws.events_dir,
        ListingMode::Cached,
        ws.settings.clock.real_ns(),
    )
}

pub(crate) fn claim_files_afresh(ws: &Workspace) -> Result<(Arc<[PathBuf]>, Option<Stamp>), Error> {
    let now_ns = ws.settings.clock.real_ns();
    let mut claims = ws.claims.borrow_mut();
    let mode = if ws.holding() {
        ListingMode::Cached
    } else {
        ListingMode::Afresh
    };
    let files = claims.list(&ws.events_dir, mode, now_ns)?;
    Ok((files, claims.stamp()))
}

pub fn claim_keys(ws: &Workspace, files: &Arc<[PathBuf]>) -> Arc<[Option<FileKey>]> {
    ws.claims
        .borrow_mut()
        .keys(files, ws.lock_state(), ws.settings.prepare_workers)
}

pub fn encode_events(
    events: impl IntoIterator<Item = impl Borrow<Value>>,
) -> Result<Vec<u8>, Error> {
    Ok(json::write_lines(events)?.into_bytes())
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
pub(crate) enum AttemptReads {
    Lenient,
    Strict,
}

pub fn load_journal(ws: &Workspace) -> Result<Journal, Error> {
    ws.ensure_tracker("load_journal")?;
    let segments = segments_for_read(ws)?;
    let mut journal = Journal::new();
    load_listed_into(
        ws,
        &segments,
        ContentSums::Skip,
        ws.attempt_reads,
        &mut journal,
    )?;
    Ok(journal)
}

pub fn load_journal_strict_into(
    ws: &Workspace,
    journal: &mut Journal,
) -> Result<BTreeSet<EventId>, Error> {
    ws.ensure_tracker("load_journal_strict_into")?;
    let segments = segments_for_read(ws)?;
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
    pub(crate) sum: Option<beadroll_core::projection::ContentSum>,
}

pub(crate) struct Loaded {
    pub(crate) journal: Journal,
    pub(crate) attempt_error: Option<IoError>,
    pub(crate) whole: bool,
    pub(crate) segments: Vec<(
        Option<FileKey>,
        Option<beadroll_core::projection::ContentSum>,
    )>,
    pub(crate) attempts: Vec<AttemptFile>,
    pub(crate) listing: (Arc<[PathBuf]>, Option<Stamp>),
}

struct LoadedMeta {
    ignored_attempt_deps: BTreeSet<EventId>,
    attempt_error: Option<IoError>,
    whole: bool,
    segments: Vec<(
        Option<FileKey>,
        Option<beadroll_core::projection::ContentSum>,
    )>,
    attempts: Vec<AttemptFile>,
    listing: (Arc<[PathBuf]>, Option<Stamp>),
}

pub(crate) fn load_listed(
    ws: &Workspace,
    segments: &[PathBuf],
    summed: ContentSums,
) -> Result<Loaded, Error> {
    let mut journal = Journal::new();
    let meta = load_listed_into(ws, segments, summed, ws.attempt_reads, &mut journal)?;
    Ok(Loaded {
        journal,
        attempt_error: meta.attempt_error,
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
    let files = segments.iter().map(|path| {
        ws.settings.failpoints.hit("journal.before-read");
        let (data, key) = read_keyed(path).map_err(|e| IoError::at(&e, path))?;
        whole &= data.last().is_none_or(|last| *last == b'\n');
        held.push((
            key,
            (summed == ContentSums::Compute).then(|| content_sum(&data)),
        ));
        Ok(window::Segment {
            bytes: data,
            origin: path.display().to_string(),
            replica: folder_name(path, 1),
        })
    });
    window::read(journal, ws.settings.prepare_workers, files)?;
    let mut attempts = Vec::new();
    let mut attempt_error = None;
    let listing = claim_files_afresh(ws)?;
    ahead::visit(ws, &listing.0, |path, bytes| {
        let origin = path.display().to_string();
        let replica = folder_name(path, 2);
        let (key, sum) = match bytes {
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
            Err(error) => {
                attempt_error.get_or_insert_with(|| IoError::at(&error, path));
                journal.report(unreadable_attempt(origin));
                (None, None)
            }
        };
        attempts.push(AttemptFile {
            path: path.clone(),
            key,
            sum,
        });
        Ok(())
    })?;
    journal.settle();
    Ok(LoadedMeta {
        ignored_attempt_deps,
        attempt_error,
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

#[cfg(test)]
mod tests;
