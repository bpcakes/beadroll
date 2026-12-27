use std::collections::BTreeMap;
use std::path::Path;

use beadroll_core::id::{EventId, ReplicaId};
use beadroll_core::journal::{attempt_identity, pending_attempt_writer, read_attempt};
use beadroll_core::published::JournalEntryPath;
use beadroll_git::Oid;
use beadroll_store::{AttemptPayload, FileMode, read, write_atomic};

use super::{Merging, PendingCleanup, fork_path};
use crate::error::Error;

impl Merging<'_, '_, '_, '_> {
    fn retire_pending_twin(
        &mut self,
        attempt_id: &str,
        accepted: &Path,
        kind: Twin,
    ) -> Result<(), Error> {
        let Some(twin) = self.pending.remove(attempt_id) else {
            return Ok(());
        };
        beadroll_store::flush_parent(accepted, &self.link.ws.settings.failpoints)?;
        match (self.pending_cleanup, kind) {
            (PendingCleanup::Ownership, _) => self.facts.confirmed_pending.push(twin),
            (PendingCleanup::Sync, Twin::Damaged(bytes)) => {
                self.facts.damaged_pending.insert(twin, bytes);
            }
            (PendingCleanup::Sync, Twin::Identical) => self.facts.intact_pending.push(twin),
            _ => beadroll_store::remove(&twin)?,
        }
        Ok(())
    }

    pub(super) fn merge_attempt(
        &mut self,
        tip: &Oid,
        path: &str,
        entry: &JournalEntryPath<'_>,
        sha: &Oid,
        local: &BTreeMap<String, Oid>,
        own: Option<ReplicaId>,
    ) -> Result<bool, Error> {
        self.facts.remote_counts.insert(path.to_owned(), 1);
        let attempt_id = entry.file.strip_suffix(".json").unwrap_or(entry.file);
        let target = self.link.ws.dir.join(path);
        let pending = self.pending.get(attempt_id);
        if local.get(path) == Some(sha) && pending.is_none() {
            return Ok(false);
        }
        let theirs = self.link.blob(tip, sha)?;
        let twin = match pending {
            Some(file) => pending_twin(read(file)?, &theirs, entry, attempt_id, own),
            None => None,
        };
        let installed = match twin {
            Some(Twin::ConflictingWriter(writer)) => {
                return Err(Error::AttemptFork(format!(
                    "{path} on the remote belongs to this machine, but the pending attempt names \
                     replica {writer}"
                )));
            }
            Some(Twin::Different) => {
                if target.exists() && read(&target)? == theirs {
                    self.retire_pending_twin(attempt_id, &target, Twin::Different)?;
                    return Ok(false);
                }
                return Err(Error::AttemptFork(format!(
                    "{path} on the remote is not the attempt this machine has pending under that \
                     id: the machine identity is in use somewhere else"
                )));
            }
            Some(Twin::Damaged(_)) => target.exists() && read(&target)? == theirs,
            Some(Twin::Identical) | None => local.get(path) == Some(sha),
        };
        let new = !installed && !target.exists();
        if !installed {
            if !new && !matches!(twin, Some(Twin::Identical)) {
                write_atomic(
                    &fork_path(self.link, &target),
                    &read(&target)?,
                    FileMode::Private,
                    &self.link.ws.settings.failpoints,
                )?;
                self.facts.forks.push(path.to_owned());
            }
            self.write_journal(path, &target, &theirs, Some(sha))?;
            self.link.ws.forget_claims(&target);
        }
        if let Some(kind) = twin {
            self.retire_pending_twin(attempt_id, &target, kind)?;
            self.facts.matched.extend(matched_events(&theirs));
            return Ok(false);
        }
        Ok(new)
    }
}

enum Twin {
    Identical,
    Damaged(Vec<u8>),
    Different,
    ConflictingWriter(ReplicaId),
}

fn pending_twin(
    ours: Vec<u8>,
    theirs: &[u8],
    entry: &JournalEntryPath<'_>,
    id: &str,
    own: Option<ReplicaId>,
) -> Option<Twin> {
    let placed = attempt_identity(theirs)
        .map(|(writer, first)| writer == entry.replica && Some(first) == EventId::parse(id));
    if ours == theirs
        && let Some(matches) = placed
    {
        return matches.then_some(Twin::Identical);
    }
    match pending_attempt_writer(&ours) {
        Some(writer) if writer == entry.replica => Some(Twin::Different),
        // An unreadable publication at our own path cannot prove the command never landed.
        _ if own != Some(entry.replica) || placed == Some(false) => None,
        Some(writer) => Some(Twin::ConflictingWriter(writer)),
        None => Some(Twin::Damaged(ours)),
    }
}

// An accepted file keeps its receipt even if this client cannot confirm its events.
pub(super) fn matched_events(data: &[u8]) -> Option<Vec<EventId>> {
    let events = read_attempt(data, "", None);
    AttemptPayload::parse(&events).ok()?;
    events
        .iter()
        .map(|event| EventId::parse(event.get("id")?.as_str()?))
        .collect()
}
