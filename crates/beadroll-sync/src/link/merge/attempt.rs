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
    fn retire_pending_twin(&mut self, attempt_id: &str, accepted: &Path) -> Result<(), Error> {
        let Some(twin) = self.pending.remove(attempt_id) else {
            return Ok(());
        };
        beadroll_store::flush_parent(accepted, &self.link.ws.settings.failpoints)?;
        match self.pending_cleanup {
            PendingCleanup::Immediate => beadroll_store::remove(&twin)?,
            PendingCleanup::Deferred => self.facts.confirmed_pending.push(twin),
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
            Some(file) => pending_twin(&read(file)?, &theirs, entry, attempt_id, own),
            None => None,
        };
        if let Some(Twin::Identical) = twin {
            if local.get(path) != Some(sha) {
                self.write_journal(path, &target, &theirs, Some(sha))?;
                self.link.ws.forget_claims(&target);
            }
            self.retire_pending_twin(attempt_id, &target)?;
            self.facts.matched.extend(matched_events(&theirs));
            return Ok(false);
        }
        if let Some(twin) = &twin {
            if target.exists() && read(&target)? == theirs {
                self.retire_pending_twin(attempt_id, &target)?;
                return Ok(false);
            }
            if matches!(twin, Twin::Different) {
                return Err(Error::AttemptFork(format!(
                    "{path} on the remote is not the attempt this machine has pending under that \
                     id: the machine identity is in use somewhere else"
                )));
            }
        } else if local.get(path) == Some(sha) {
            return Ok(false);
        }
        let new = if target.exists() {
            write_atomic(
                &fork_path(self.link, &target),
                &read(&target)?,
                FileMode::Private,
                &self.link.ws.settings.failpoints,
            )?;
            self.facts.forks.push(path.to_owned());
            false
        } else {
            true
        };
        self.write_journal(path, &target, &theirs, Some(sha))?;
        self.link.ws.forget_claims(&target);
        if let Some(Twin::Damaged) = twin {
            self.retire_pending_twin(attempt_id, &target)?;
            self.facts.matched.extend(matched_events(&theirs));
            return Ok(false);
        }
        Ok(new)
    }
}

enum Twin {
    Identical,
    Damaged,
    Different,
}

fn pending_twin(
    ours: &[u8],
    theirs: &[u8],
    entry: &JournalEntryPath<'_>,
    id: &str,
    own: Option<ReplicaId>,
) -> Option<Twin> {
    let identical = ours == theirs;
    if !identical {
        if let Some(writer) = pending_attempt_writer(ours) {
            return (writer == entry.replica).then_some(Twin::Different);
        }
        // Only a damaged pending file needs the machine identity to tell us its writer.
        if own != Some(entry.replica) {
            return None;
        }
    }
    if attempt_identity(theirs)? != (entry.replica, EventId::parse(id)?) {
        return None;
    }
    Some(if identical {
        Twin::Identical
    } else {
        Twin::Damaged
    })
}

// An accepted file keeps its receipt even if this client cannot confirm its events.
fn matched_events(data: &[u8]) -> Option<Vec<EventId>> {
    let events = read_attempt(data, "", None);
    AttemptPayload::parse(&events).ok()?;
    events
        .iter()
        .map(|event| EventId::parse(event.get("id")?.as_str()?))
        .collect()
}
