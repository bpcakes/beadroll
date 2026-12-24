use std::collections::BTreeMap;

use beadroll_core::board::journal::ForeignPast;
use beadroll_core::id::{EventId, ReplicaId};
use beadroll_git::Oid;
use beadroll_store::{PinnedBoardEvents, complete_board_prefix, read};

use super::preflight::{
    RemoteReplicaMap, classify_replica_filename_relation, collect_local_segments,
};
use super::{BoardMergeScope, Merging, SegmentChange, segment_change};
use crate::board_sync::local::LocalSegments;
use crate::board_sync::remote::BoardRemote;
use crate::error::Error;

fn changed_history(id: EventId) -> Error {
    Error::JournalFork(format!(
        "board event {id} differs from the history observed by local edits. \
         Preserve this store and restore the original remote history before syncing."
    ))
}

// Check new versions on every replica, including the old replica a rekey will install
// separately. An append alone can introduce a version that survives a later fork.
pub(super) fn check_foreign_history(
    remote: &mut dyn BoardRemote,
    at: Merging<'_>,
    published: &RemoteReplicaMap<'_>,
    local: &LocalSegments,
    events: &PinnedBoardEvents,
) -> Result<(), Error> {
    let Merging {
        ws,
        tip,
        own,
        scope,
    } = at;
    if !events.has_replica(own) {
        return Ok(());
    }
    let mut changes = published
        .iter()
        .flat_map(|(&replica, segments)| {
            segments.values().filter_map(move |&(path, oid)| {
                local
                    .get(path)
                    .is_none_or(|(mine, _)| mine != oid)
                    .then_some((replica, oid))
            })
        })
        .peekable();
    if changes.peek().is_none() && scope == BoardMergeScope::AllReplicas {
        return Ok(());
    }
    let past = events.foreign_past(ws, own)?;
    if past.is_empty() {
        return Ok(());
    }
    for (replica, oid) in changes {
        ws.settings.git.check()?;
        let blob = remote.segment(tip, oid)?;
        if let Some(id) = past.conflict(&blob, replica) {
            return Err(changed_history(id));
        }
    }
    if let Some(id) = past.canonical_conflict() {
        // Published replies can remain on the former replica. Switching identities
        // would leave them unprotected if a later pull promoted one of the variants.
        if !scope.includes(own) {
            return Err(changed_history(id));
        }
        let files = collect_local_segments(ws, events, |_, replica, _| Ok(replica != own))?;
        let empty = BTreeMap::new();
        for (replica, existing) in files {
            let segments = published.get(&replica).unwrap_or(&empty);
            let divergent = classify_replica_filename_relation(tip, replica, &existing, segments)?;
            let mut fork = ForkCheck {
                replica,
                existing: &existing,
                segments,
                past: &past,
                archive_from: divergent,
            };
            fork.check(remote, at, local)?;
        }
    }
    Ok(())
}

struct ForkCheck<'a> {
    replica: ReplicaId,
    existing: &'a BTreeMap<String, String>,
    segments: &'a BTreeMap<String, (&'a str, &'a Oid)>,
    past: &'a ForeignPast,
    archive_from: Option<String>,
}

impl ForkCheck<'_> {
    fn check(
        &mut self,
        remote: &mut dyn BoardRemote,
        Merging { ws, tip, .. }: Merging<'_>,
        local: &LocalSegments,
    ) -> Result<(), Error> {
        for (file, path) in self.existing {
            let incoming = self.segments.get(file).map(|&(_, oid)| oid);
            if let Some(oid) = incoming
                && local.get(path).is_some_and(|(mine, _)| mine == oid)
            {
                continue;
            }

            // Higher divergent files are removed before any replacements are installed.
            let archived = self.archive_from.as_ref().is_some_and(|from| file >= from);
            if incoming.is_none() && !archived {
                continue;
            }
            ws.settings.git.check()?;
            let prior = read(&ws.dir.join(path))?;
            let replacement = match incoming {
                Some(oid) if !archived => complete_board_prefix(&remote.segment(tip, oid)?),
                _ => Vec::new(),
            };
            if !archived {
                if !matches!(
                    segment_change(
                        file,
                        Some(self.existing),
                        self.segments,
                        &prior,
                        &replacement
                    ),
                    SegmentChange::Replace
                ) {
                    continue;
                }
                self.archive_from = Some(file.clone());
            }
            if let Some(id) = self
                .past
                .displaced_variant(self.replica, &prior, &replacement)
            {
                return Err(changed_history(id));
            }
        }
        Ok(())
    }
}
