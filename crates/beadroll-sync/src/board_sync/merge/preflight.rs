use std::collections::{BTreeMap, BTreeSet};

use std::path::Path;

use beadroll_core::id::ReplicaId;
use beadroll_core::journal::JournalOrder;
use beadroll_core::published::JournalPath;
use beadroll_git::{Oid, TreeEntry};
use beadroll_store::{
    BoardStore, PinnedBoardEvents, Workspace, check_journal_destinations, pin_board_events,
    relative,
};

use super::BoardMergeScope;
use crate::error::Error;

pub(super) type LocalReplicaMap = BTreeMap<ReplicaId, BTreeMap<String, String>>;
pub(super) type RemoteReplicaMap<'a> = BTreeMap<ReplicaId, BTreeMap<String, (&'a str, &'a Oid)>>;

pub(super) fn classify_replica_filename_relation(
    tip: &Oid,
    replica: ReplicaId,
    local_files: &BTreeMap<String, String>,
    remote_segments: &BTreeMap<String, (&str, &Oid)>,
) -> Result<Option<String>, Error> {
    let mut l_iter = local_files.keys().peekable();
    let mut r_iter = remote_segments.keys().peekable();
    let mut interval_local_first: Option<&str> = None;
    let mut interval_has_remote = false;
    let mut first_missing_lower: Option<&str> = None;
    let mut first_divergent: Option<&str> = None;

    loop {
        match (l_iter.peek().copied(), r_iter.peek().copied()) {
            (Some(l), Some(r)) => match l.cmp(r) {
                std::cmp::Ordering::Equal => {
                    if let Some(local_first) = interval_local_first {
                        first_missing_lower.get_or_insert(local_first);
                    }
                    interval_local_first = None;
                    interval_has_remote = false;
                    l_iter.next();
                    r_iter.next();
                }
                std::cmp::Ordering::Less => {
                    interval_local_first.get_or_insert(l.as_str());
                    l_iter.next();
                }
                std::cmp::Ordering::Greater => {
                    interval_has_remote = true;
                    r_iter.next();
                }
            },
            (Some(l), None) => {
                interval_local_first.get_or_insert(l.as_str());
                l_iter.next();
            }
            (None, Some(_)) => {
                interval_has_remote = true;
                r_iter.next();
            }
            (None, None) => break,
        }
    }
    if let Some(local_first) = interval_local_first
        && interval_has_remote
    {
        first_divergent.get_or_insert(local_first);
    }
    if let Some(missing_local) = first_missing_lower {
        return Err(Error::RemoteDamaged(format!(
            "board tree at {tip} for replica {replica} is missing lower segment \
             {missing_local} while containing higher segments"
        )));
    }
    Ok(first_divergent.map(str::to_owned))
}

pub(super) fn collect_local_segments(
    ws: &Workspace,
    events: &PinnedBoardEvents,
    mut include: impl FnMut(&Path, ReplicaId, &str) -> Result<bool, Error>,
) -> Result<LocalReplicaMap, Error> {
    let mut files = LocalReplicaMap::new();
    for path in events.paths() {
        ws.settings.git.check()?;
        let rel = relative(ws, &path);
        if let Some(parsed) = JournalPath::canonical(&rel)
            && parsed.kind == JournalOrder::Sequenced
            && include(&path, parsed.replica, parsed.file)?
        {
            files
                .entry(parsed.replica)
                .or_default()
                .insert(parsed.file.to_owned(), rel);
        }
    }
    Ok(files)
}

pub(super) fn collect_remote_segments<'a>(
    ws: &Workspace,
    tip: &Oid,
    listing: &'a [TreeEntry],
    scope: BoardMergeScope,
) -> Result<RemoteReplicaMap<'a>, Error> {
    check_journal_destinations(
        ws,
        listing
            .iter()
            .filter_map(|entry| std::str::from_utf8(&entry.path).ok())
            .filter_map(JournalPath::canonical)
            .filter(|parsed| {
                parsed.kind == JournalOrder::Sequenced && scope.includes(parsed.replica)
            }),
    )?;
    let mut remote_by_replica: RemoteReplicaMap<'a> = BTreeMap::new();
    for entry in listing {
        let Ok(path) = std::str::from_utf8(&entry.path) else {
            continue;
        };
        let Some(parsed) = JournalPath::canonical(path) else {
            continue;
        };
        if parsed.kind == JournalOrder::Sequenced
            && remote_by_replica
                .entry(parsed.replica)
                .or_default()
                .insert(parsed.file.to_owned(), (path, &entry.oid))
                .is_some()
        {
            return Err(Error::RemoteDamaged(format!(
                "duplicate canonical segment entry {path:?} in board tree at {tip}"
            )));
        }
    }
    Ok(remote_by_replica)
}

/// Preflight remote segment layout and local destination paths before a rekey commit so
/// predictable `RemoteDamaged` or destination-path failures abort before `binding.json` swaps.
pub(crate) fn preflight_board_merge(
    store: &BoardStore,
    tip: &Oid,
    listing: &[TreeEntry],
    old_replica: ReplicaId,
    removed_old_files: &BTreeSet<String>,
) -> Result<(), Error> {
    let ws = store.workspace();
    let remote_by_replica =
        collect_remote_segments(ws, tip, listing, BoardMergeScope::AllReplicas)?;
    let local_by_replica =
        collect_local_segments(ws, &pin_board_events(ws)?, |_, replica, file| {
            Ok(replica != old_replica || !removed_old_files.contains(file))
        })?;
    for (replica, segments) in remote_by_replica {
        if let Some(local_files) = local_by_replica.get(&replica) {
            let _ = classify_replica_filename_relation(tip, replica, local_files, &segments)?;
        }
    }
    Ok(())
}
