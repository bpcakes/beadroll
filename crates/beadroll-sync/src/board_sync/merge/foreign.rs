use std::collections::BTreeMap;

use beadroll_core::id::ReplicaId;
use beadroll_git::Oid;
use beadroll_store::{PinnedBoardEvents, git_blob_oid};

use super::has_higher_segment;
use super::preflight::{LocalReplicaMap, RemoteReplicaMap};
use crate::error::Error;
use crate::link::Link;

type LocalBlobs = BTreeMap<String, (Oid, u64)>;

fn may_displace(
    link: &mut Link<'_>,
    tip: &Oid,
    own: ReplicaId,
    remote: &RemoteReplicaMap<'_>,
    local: &LocalBlobs,
    files: &LocalReplicaMap,
) -> Result<bool, Error> {
    for (&replica, existing) in files {
        if replica == own {
            continue;
        }
        let Some(segments) = remote.get(&replica) else {
            return Ok(true);
        };
        for (file, path) in existing {
            let Some(&(_, oid)) = segments.get(file) else {
                return Ok(true);
            };
            let Some((old_oid, len)) = local.get(path) else {
                return Ok(true);
            };
            if old_oid == oid {
                continue;
            }
            if has_higher_segment(existing, file) {
                return Ok(true);
            }
            link.workspace().settings.git.check()?;
            let blob = link.blob(tip, oid)?;
            let Some(prefix) = usize::try_from(*len).ok().and_then(|n| blob.get(..n)) else {
                return Ok(true);
            };
            if git_blob_oid(old_oid.format(), prefix)? != *old_oid {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

// Check the whole incoming change before installing even one segment. A displaced
// UUID can reappear in a different segment, on another replica or in a later pull.
pub(super) fn check_foreign_history(
    link: &mut Link<'_>,
    tip: &Oid,
    own: ReplicaId,
    remote: &RemoteReplicaMap<'_>,
    local: &LocalBlobs,
    files: &LocalReplicaMap,
    events: &PinnedBoardEvents,
) -> Result<(), Error> {
    if !events.has_replica(own) {
        return Ok(());
    }
    let changes: Vec<_> = remote
        .iter()
        .flat_map(|(&replica, segments)| {
            segments.values().filter_map(move |&(path, oid)| {
                local
                    .get(path)
                    .is_none_or(|(mine, _)| mine != oid)
                    .then_some((replica, oid))
            })
        })
        .collect();
    if changes.is_empty() {
        return Ok(());
    }
    // Even an append can introduce a second version of an ID before removing
    // the original. Check concurrent arrivals while local work is outstanding.
    let concurrent = changes.iter().any(|(replica, _)| *replica != own)
        && files.get(&own).is_none_or(|segments| {
            segments.iter().any(|(file, path)| {
                let mine = local.get(path).map(|(oid, _)| oid);
                let theirs = remote
                    .get(&own)
                    .and_then(|files| files.get(file))
                    .map(|(_, oid)| *oid);
                mine != theirs
            })
        });
    if !concurrent
        && !events.has_fork_archives()
        && !may_displace(link, tip, own, remote, local, files)?
    {
        return Ok(());
    }
    let ws = link.workspace();
    let past = events.foreign_past(ws, own)?;
    for (replica, oid) in changes {
        ws.settings.git.check()?;
        let blob = link.blob(tip, oid)?;
        if let Some(id) = past.conflict(&blob, replica) {
            return Err(Error::JournalFork(format!(
                "board event {id} differs from the history observed by local edits. \
                 Preserve this store and restore the original remote history before syncing."
            )));
        }
    }
    Ok(())
}
