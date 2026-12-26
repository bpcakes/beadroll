mod bootstrap;
mod types;

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use beadroll_core::id::ReplicaId;
use beadroll_core::journal::{JournalOrder, read_attempt};
use beadroll_core::json::Value;
use beadroll_core::published::{JournalEntryPath, JournalPath};
use beadroll_core::text::newlines;
use beadroll_git::Oid;
use beadroll_store::{
    AttemptPayload, FileMode, Memo, Sourced, Unflushed, check_journal_destinations,
    complete_prefix, extend_segment, pending_files, read, relative, repair_tail, replica_id,
    segment_files, write_atomic, write_atomic_unflushed,
};

pub use self::types::MergeProgress;
pub(crate) use self::types::{MergeError, MergeFacts, Merged};
use super::Link;
use crate::error::{Error, OWN_CHAIN};
use crate::link::write::BlobUse;
use crate::synchronise::RenameBaseline;
use crate::tx::{Deferred, DeferredGuard, DeferredOwned, Spent};

#[cfg(test)]
pub(crate) fn drop_probe(ws: &beadroll_store::Workspace) -> Option<crate::tx::DropProbe> {
    drop_tests::probe(ws)
}

const OWN_FORK: &str = "this machine's journal differs from the published one: the same machine \
                        identity is being used from two places. Give one of them a new identity.";

fn fork_path(link: &Link<'_>, target: &Path) -> PathBuf {
    let name = target.file_name().unwrap_or_default().to_string_lossy();
    target.with_file_name(format!("{name}.fork-{}", link.ws.settings.clock.real_ns()))
}

fn stem(path: &Path) -> String {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    match name.rfind('.') {
        Some(at) if at > 0 => name[..at].to_owned(),
        _ => name.into_owned(),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PendingCleanup {
    Immediate,
    Deferred,
}

struct Merging<'l, 'w, 'b, 'd> {
    link: &'l mut Link<'w>,
    baseline: &'b mut RenameBaseline,
    pending_cleanup: PendingCleanup,
    /// The files that are pending, by the ids of their attempts, until they are settled.
    pending: HashMap<String, PathBuf>,
    deferred: &'d Deferred,
    facts: DeferredOwned<'d, MergeFacts>,
    wrote: bool,
    unflushed: Unflushed,
    found: Option<DeferredGuard<'d, Sourced>>,
}

impl Link<'_> {
    pub fn merge(&mut self, tip: Option<&Oid>) -> Result<i64, Error> {
        self.retained = Spent::default();
        let mut baseline = RenameBaseline::Skip;
        let mut deferred = Deferred::detached();
        let (result, facts) = {
            let mut merging =
                Merging::new(self, &mut baseline, PendingCleanup::Immediate, &deferred);
            let outcome = match merging.run(tip) {
                Ok((_state, pulled)) => Ok(pulled),
                Err(failed) => Err(failed.error),
            };
            let facts = std::mem::take(&mut *merging.facts);
            (outcome, facts)
        };
        self.remote_counts = facts.remote_counts;
        self.forks = facts.forks;
        if let Some(sourced) = deferred.take_sourced() {
            self.retained = Spent::from_projection(sourced.into_projection());
        }
        result
    }

    pub(crate) fn merge_for_sync<'d>(
        &mut self,
        tip: Option<&Oid>,
        baseline: &mut RenameBaseline,
        deferred: &'d Deferred,
    ) -> Result<Merged<'d>, MergeError<'d>> {
        self.merge_internal(tip, baseline, PendingCleanup::Immediate, deferred)
    }

    pub(crate) fn merge_from<'d>(
        &mut self,
        tip: Option<&Oid>,
        deferred: &'d Deferred,
    ) -> Result<Merged<'d>, Error> {
        let mut baseline = RenameBaseline::Skip;
        self.merge_internal(tip, &mut baseline, PendingCleanup::Deferred, deferred)
            .map_err(|failed| failed.error)
    }

    fn merge_internal<'d>(
        &mut self,
        tip: Option<&Oid>,
        baseline: &mut RenameBaseline,
        pending_cleanup: PendingCleanup,
        deferred: &'d Deferred,
    ) -> Result<Merged<'d>, MergeError<'d>> {
        let mut merging = Merging::new(self, baseline, pending_cleanup, deferred);
        let (state, pulled) = match merging.run(tip) {
            Ok(done) => done,
            Err(mut failed) => {
                if merging.wrote || !merging.facts.confirmed.is_empty() {
                    failed.progress = MergeProgress::Merged;
                }
                for path in &merging.facts.confirmed_pending {
                    let _ = beadroll_store::remove(path);
                }
                return Err(failed);
            }
        };
        let progress = if merging.wrote || pulled > 0 || !merging.facts.confirmed.is_empty() {
            MergeProgress::Merged
        } else {
            MergeProgress::Untouched
        };
        Ok(Merged {
            state,
            pulled,
            progress,
            facts: merging.facts,
        })
    }
}

impl<'l, 'w, 'b, 'd> Merging<'l, 'w, 'b, 'd> {
    fn new(
        link: &'l mut Link<'w>,
        baseline: &'b mut RenameBaseline,
        pending_cleanup: PendingCleanup,
        deferred: &'d Deferred,
    ) -> Self {
        Self {
            link,
            baseline,
            pending_cleanup,
            pending: HashMap::new(),
            deferred,
            facts: deferred.hold_owned(MergeFacts::default()),
            wrote: false,
            unflushed: Unflushed::new(),
            found: None,
        }
    }

    fn run(
        &mut self,
        tip: Option<&Oid>,
    ) -> Result<(DeferredGuard<'d, Sourced>, i64), MergeError<'d>> {
        let plain = |error: Error| MergeError {
            error,
            unwritten: None,
            progress: MergeProgress::Untouched,
        };
        self.link.memo = Some(Memo::load(self.link.ws));
        self.link.known.before_merge();
        let mut pulled: i64 = 0;
        for path in segment_files(self.link.ws).map_err(|e| plain(e.into()))? {
            if JournalPath::is_canonical_segment(&relative(self.link.ws, &path)) {
                repair_tail(self.link.ws, &path).map_err(|e| plain(e.into()))?;
            }
        }
        self.found = if self.baseline.needs_initial_projection() {
            Some(
                self.deferred
                    .projection_sourced(self.link.ws)
                    .map_err(plain)?,
            )
        } else {
            None
        };
        let own = replica_id(&self.link.ws.settings).map_err(|e| plain(e.into()))?;
        self.pending = pending_files(self.link.ws)
            .map_err(|e| plain(e.into()))?
            .into_iter()
            .map(|path| (stem(&path), path))
            .collect();
        pulled += match self.merge_listing(tip, own) {
            Ok(merged) => merged,
            Err(error) => {
                let unwritten = matches!(error, Error::SyncRepoDamaged(_))
                    .then(|| self.found.take().map(Box::new))
                    .flatten();
                return Err(MergeError {
                    error,
                    unwritten,
                    progress: MergeProgress::Untouched,
                });
            }
        };
        self.link.save_memo();
        let merged = match self.found.take() {
            Some(found) if !self.wrote => found,
            _ => self
                .deferred
                .projection_sourced(self.link.ws)
                .map_err(plain)?,
        };
        if let Some(own) = &own
            && merged
                .as_ref()
                .is_some_and(|sourced| sourced.state().chain_breaks().contains_key(own.as_str()))
        {
            return Err(plain(Error::JournalFork(OWN_CHAIN.to_owned())));
        }
        Ok((merged, pulled))
    }

    fn merge_listing(&mut self, tip: Option<&Oid>, own: Option<ReplicaId>) -> Result<i64, Error> {
        let mut pulled = 0;
        if let Some(tip) = tip {
            let local = self.link.local_blobs(BlobUse::Comparison)?;
            let listing = self.link.listing(tip)?;
            check_journal_destinations(
                self.link.ws,
                listing
                    .iter()
                    .filter_map(|entry| std::str::from_utf8(&entry.path).ok())
                    .filter_map(JournalPath::canonical),
            )?;
            if local.is_empty() && self.pending.is_empty() && self.can_bootstrap(&listing) {
                pulled += self.bootstrap(tip, &listing)?;
            } else {
                for entry in listing {
                    let Ok(path) = String::from_utf8(entry.path) else {
                        continue;
                    };
                    let Some(parsed) = JournalPath::canonical(&path) else {
                        continue;
                    };
                    match parsed.kind {
                        JournalOrder::Attempt => {
                            if self.merge_attempt(tip, &path, &parsed, &entry.oid, &local, own)? {
                                pulled += 1;
                            }
                        }
                        JournalOrder::Sequenced => {
                            pulled += self.merge_segment(
                                tip,
                                &path,
                                parsed.replica,
                                &entry.oid,
                                &local,
                                own,
                            )?;
                        }
                    }
                }
            }
        }
        std::mem::take(&mut self.unflushed).flush(&self.link.ws.settings.failpoints)?;
        Ok(pulled)
    }

    fn write_journal(
        &mut self,
        path: &str,
        target: &Path,
        data: &[u8],
        blob: Option<&Oid>,
    ) -> Result<(), Error> {
        self.before_writing();
        if self.baseline.is_captured() && target.exists() {
            self.baseline.unsettle();
        }
        write_atomic_unflushed(
            target,
            data,
            &mut self.unflushed,
            &self.link.ws.settings.failpoints,
        )?;
        self.wrote(path, target, data, blob);
        Ok(())
    }

    fn before_writing(&mut self) {
        if self.wrote || !self.baseline.needs_initial_projection() {
            return;
        }
        if let Some(found) = self
            .found
            .take()
            .and_then(DeferredGuard::release_for_replacement)
        {
            // Release the pre-merge projection before loading the post-merge projection so a
            // reporting sync does not hold two projections on the heap at once.
            self.baseline.capture_before_write(self.link.ws, found);
        }
    }

    fn wrote(&mut self, path: &str, target: &Path, data: &[u8], blob: Option<&Oid>) {
        self.wrote = true;
        self.link.memo().wrote(path, target, data, blob);
    }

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

    fn merge_attempt(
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
        let pending = self
            .pending
            .get(attempt_id)
            .filter(|_| own.is_none_or(|replica| replica == entry.replica));
        if local.get(path) == Some(sha) && pending.is_none() {
            return Ok(false);
        }
        let theirs = self.link.blob(tip, sha)?;
        let twin = match pending {
            Some(file) => pending_twin(&read(file)?, &theirs, entry, attempt_id, own),
            None => None,
        };
        if let Some(twin) = twin {
            if twin == Twin::Identical {
                if local.get(path) != Some(sha) {
                    self.write_journal(path, &target, &theirs, Some(sha))?;
                    self.link.ws.forget_claims(&target);
                }
                self.retire_pending_twin(attempt_id, &target)?;
                self.facts.confirmed.push(attempt_id.to_owned());
                return Ok(false);
            }
            if target.exists() && read(&target)? == theirs {
                self.retire_pending_twin(attempt_id, &target)?;
                return Ok(false);
            }
            if twin == Twin::Different {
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
        if twin == Some(Twin::Damaged) {
            self.retire_pending_twin(attempt_id, &target)?;
            self.facts.confirmed.push(attempt_id.to_owned());
            return Ok(false);
        }
        Ok(new)
    }

    fn merge_segment(
        &mut self,
        tip: &Oid,
        path: &str,
        replica: ReplicaId,
        sha: &Oid,
        local: &BTreeMap<String, Oid>,
        own: Option<ReplicaId>,
    ) -> Result<i64, Error> {
        let target = self.link.ws.dir.join(path);
        if local.get(path) == Some(sha) {
            let lines = self.link.memo().lines(path, &target)?;
            self.facts.remote_counts.insert(path.to_owned(), lines);
            return Ok(0);
        }
        let ours = if target.exists() {
            read(&target)?
        } else {
            Vec::new()
        };
        let blob = self.link.blob(tip, sha)?;
        let theirs = complete_prefix(&blob);
        let written = (theirs == blob).then_some(sha);
        self.facts
            .remote_counts
            .insert(path.to_owned(), newlines(&theirs));
        if theirs == ours || ours.starts_with(&theirs) {
            return Ok(0);
        }
        if theirs.starts_with(&ours) {
            let pulled = newlines(&theirs) as i64 - newlines(&ours) as i64;
            match theirs.get(ours.len()..).filter(|_| !ours.is_empty()) {
                Some(more) => {
                    self.before_writing();
                    extend_segment(&target, more)?;
                    self.wrote(path, &target, &theirs, written);
                }
                None => self.write_journal(path, &target, &theirs, written)?,
            }
            return Ok(pulled);
        }
        if Some(replica) == own {
            return Err(Error::JournalFork(OWN_FORK.to_owned()));
        }
        write_atomic(
            &fork_path(self.link, &target),
            &ours,
            FileMode::Private,
            &self.link.ws.settings.failpoints,
        )?;
        self.write_journal(path, &target, &theirs, written)?;
        self.facts.forks.push(path.to_owned());
        Ok(0)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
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
    let twin = if ours == theirs {
        Twin::Identical
    } else {
        let pending = read_attempt(ours, "", None);
        if !pending.is_empty() {
            // Even without replica.json, a readable pending file can identify a fork.
            let writer = own.or_else(|| {
                AttemptPayload::parse(&pending)
                    .ok()
                    .map(AttemptPayload::replica)
            });
            return (writer == Some(entry.replica)).then_some(Twin::Different);
        }
        Twin::Damaged
    };
    // Replay ignores a misplaced attempt even when its bytes match the pending file.
    if own != Some(entry.replica) {
        return None;
    }
    let events = read_attempt(theirs, "", None);
    let first = events.first().and_then(|event| event.get("id"));
    let replica = Some(entry.replica.as_str());
    let matches = first.and_then(Value::as_str) == Some(id)
        && events
            .iter()
            .all(|event| event.get("replica").and_then(Value::as_str) == replica);
    matches.then_some(twin)
}

#[cfg(test)]
mod drop_tests;
#[cfg(test)]
mod tests;
