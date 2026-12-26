use std::collections::BTreeMap;
use std::path::Path;

use beadroll_core::id::{EventId, ReplicaId};
use beadroll_core::journal::read_attempt;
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
        if let Some(Twin::Identical(events)) = twin {
            if local.get(path) != Some(sha) {
                self.write_journal(path, &target, &theirs, Some(sha))?;
                self.link.ws.forget_claims(&target);
            }
            self.retire_pending_twin(attempt_id, &target)?;
            self.facts.matched.push(events);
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
        if let Some(Twin::Damaged(events)) = twin {
            self.retire_pending_twin(attempt_id, &target)?;
            self.facts.matched.push(events);
            return Ok(false);
        }
        Ok(new)
    }
}

enum Twin {
    Identical(Vec<EventId>),
    Damaged(Vec<EventId>),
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
        let pending = read_attempt(ours, "", None);
        if !pending.is_empty() {
            let writer = AttemptPayload::parse(&pending)
                .ok()
                .map(AttemptPayload::replica)
                .or(own);
            return (writer == Some(entry.replica)).then_some(Twin::Different);
        }
        // Only a damaged pending file needs the machine identity to tell us its writer.
        if own != Some(entry.replica) {
            return None;
        }
    }
    let events = read_attempt(theirs, "", None);
    if AttemptPayload::parse(&events).ok()?.replica() != entry.replica {
        return None;
    }
    let ids = events
        .iter()
        .map(|event| EventId::parse(event.get("id")?.as_str()?))
        .collect::<Option<Vec<_>>>()?;
    if *ids.first()? != EventId::parse(id)? {
        return None;
    }
    Some(if identical {
        Twin::Identical(ids)
    } else {
        Twin::Damaged(ids)
    })
}
