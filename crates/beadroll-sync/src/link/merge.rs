mod bootstrap;

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use beadroll_core::json::Value;
use beadroll_core::text::newlines;
use beadroll_store::{
    FileMode, Memo, Sourced, Unflushed, Workspace, complete_prefix, extend_segment, layout,
    pending_files, read, read_attempt, repair_tail, replica_id, segment_files, write_atomic,
    write_atomic_unflushed,
};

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

fn attempt_shaped(path: &str) -> bool {
    let parts: Vec<&str> = path.split('/').collect();
    let [events, machine, claims, file] = parts.as_slice() else {
        return false;
    };
    let Some(id) = file.strip_suffix(".json") else {
        return false;
    };
    *events == layout::EVENTS
        && !machine.is_empty()
        && *claims == layout::CLAIMS
        && !id.is_empty()
        && id
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f' | b'-'))
}

fn segment_shaped(path: &str) -> bool {
    let parts: Vec<&str> = path.split('/').collect();
    let [events, machine, file] = parts.as_slice() else {
        return false;
    };
    let Some(number) = file.strip_suffix(".jsonl") else {
        return false;
    };
    *events == layout::EVENTS
        && !machine.is_empty()
        && !number.is_empty()
        && number.bytes().all(|b| b.is_ascii_digit())
}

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

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum MergeProgress {
    #[default]
    Untouched,
    Merged,
}

impl MergeProgress {
    pub(crate) fn merge(self, other: Self) -> Self {
        match (self, other) {
            (Self::Untouched, Self::Untouched) => Self::Untouched,
            _ => Self::Merged,
        }
    }
}

pub(crate) struct Merged<'d> {
    pub state: DeferredGuard<'d, Sourced>,
    pub pulled: i64,
    pub progress: MergeProgress,
    pub facts: DeferredOwned<'d, MergeFacts>,
}

impl Merged<'_> {
    pub(crate) fn is_current(&self, ws: &Workspace) -> bool {
        self.state
            .as_ref()
            .is_some_and(|sourced| sourced.is_current(ws))
    }
}

pub(crate) struct MergeError<'d> {
    pub error: Error,
    pub unwritten: Option<Box<DeferredGuard<'d, Sourced>>>,
    pub progress: MergeProgress,
}

#[derive(Default)]
pub(crate) struct MergeFacts {
    pub remote_counts: HashMap<String, usize>,
    pub forks: Vec<String>,
    pub confirmed: Vec<String>,
    pub confirmed_events: Vec<Value>,
    pub confirmed_pending: Vec<PathBuf>,
    #[cfg(test)]
    pub(crate) drop_probe: Option<crate::tx::DropProbe>,
}

impl MergeFacts {
    pub(crate) fn is_empty(&self) -> bool {
        let empty = self.remote_counts.is_empty()
            && self.forks.is_empty()
            && self.confirmed.is_empty()
            && self.confirmed_events.is_empty()
            && self.confirmed_pending.is_empty();
        #[cfg(test)]
        let empty = empty && self.drop_probe.is_none();
        empty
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
    deferred: &'d Deferred,
    facts: DeferredOwned<'d, MergeFacts>,
    wrote: bool,
    unflushed: Unflushed,
    found: Option<DeferredGuard<'d, Sourced>>,
}

impl Link<'_> {
    pub fn merge(&mut self, tip: Option<&str>) -> Result<i64, Error> {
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
        self.confirmed = facts.confirmed;
        self.confirmed_events = facts.confirmed_events;
        if let Some(sourced) = deferred.take_sourced() {
            self.retained = Spent::from_projection(sourced.into_projection());
        }
        result
    }

    pub(crate) fn merge_for_sync<'d>(
        &mut self,
        tip: Option<&str>,
        baseline: &mut RenameBaseline,
        deferred: &'d Deferred,
    ) -> Result<Merged<'d>, MergeError<'d>> {
        self.merge_internal(tip, baseline, PendingCleanup::Immediate, deferred)
    }

    pub(crate) fn merge_from<'d>(
        &mut self,
        tip: Option<&str>,
        deferred: &'d Deferred,
    ) -> Result<Merged<'d>, Error> {
        let mut baseline = RenameBaseline::Skip;
        self.merge_internal(tip, &mut baseline, PendingCleanup::Deferred, deferred)
            .map_err(|failed| failed.error)
    }

    fn merge_internal<'d>(
        &mut self,
        tip: Option<&str>,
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
            deferred,
            facts: deferred.hold_owned(MergeFacts::default()),
            wrote: false,
            unflushed: Unflushed::new(),
            found: None,
        }
    }

    fn run(
        &mut self,
        tip: Option<&str>,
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
            repair_tail(self.link.ws, &path).map_err(|e| plain(e.into()))?;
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
        let pending: HashMap<String, PathBuf> = pending_files(self.link.ws)
            .into_iter()
            .map(|path| (stem(&path), path))
            .collect();
        pulled += match self.merge_listing(tip, &pending, own.as_deref()) {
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
                .is_some_and(|sourced| sourced.state().chain_breaks().contains_key(own))
        {
            return Err(plain(Error::JournalFork(OWN_CHAIN.to_owned())));
        }
        Ok((merged, pulled))
    }

    fn merge_listing(
        &mut self,
        tip: Option<&str>,
        pending: &HashMap<String, PathBuf>,
        own: Option<&str>,
    ) -> Result<i64, Error> {
        let mut pulled = 0;
        if let Some(tip) = tip {
            let local = self.link.local_blobs(BlobUse::Comparison)?;
            let listing = self.link.listing(tip)?;
            if local.is_empty() && pending.is_empty() && self.can_bootstrap(&listing) {
                pulled += self.bootstrap(tip, &listing)?;
            } else {
                for (path, sha) in listing {
                    let Ok(path) = String::from_utf8(path) else {
                        continue;
                    };
                    self.link.known.listed_blob(path.clone(), sha.clone());
                    if attempt_shaped(&path) {
                        if self.merge_attempt(tip, &path, &sha, &local, pending)? {
                            pulled += 1;
                        }
                        continue;
                    }
                    if segment_shaped(&path) {
                        pulled += self.merge_segment(tip, &path, &sha, &local, own)?;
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
        blob: Option<&str>,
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

    fn wrote(&mut self, path: &str, target: &Path, data: &[u8], blob: Option<&str>) {
        self.wrote = true;
        self.link.memo().wrote(path, target, data, blob);
    }

    fn retire_pending_twin(&mut self, pending_path: &Path, accepted: &Path) -> Result<(), Error> {
        beadroll_store::flush_parent(accepted, &self.link.ws.settings.failpoints)?;
        match self.pending_cleanup {
            PendingCleanup::Immediate => beadroll_store::remove(pending_path)?,
            PendingCleanup::Deferred => self
                .facts
                .confirmed_pending
                .push(pending_path.to_path_buf()),
        }
        Ok(())
    }

    fn merge_attempt(
        &mut self,
        tip: &str,
        path: &str,
        sha: &str,
        local: &BTreeMap<String, String>,
        pending: &HashMap<String, PathBuf>,
    ) -> Result<bool, Error> {
        self.facts.remote_counts.insert(path.to_owned(), 1);
        let attempt_id = stem(Path::new(path));
        let target = self.link.ws.dir.join(path);
        let ours_pending = pending.get(&attempt_id);
        if local.get(path).map(String::as_str) == Some(sha) && ours_pending.is_none() {
            return Ok(false);
        }
        let theirs = self.link.blob(tip, sha)?;
        if let Some(pending_path) = ours_pending {
            if read(pending_path)? != theirs {
                if target.exists() && read(&target)? == theirs {
                    self.retire_pending_twin(pending_path, &target)?;
                    return Ok(false);
                }
                return Err(Error::AttemptFork(format!(
                    "{path} on the remote is not the attempt this machine has pending under that \
                     id: the machine identity is in use somewhere else"
                )));
            }
            if local.get(path).map(String::as_str) != Some(sha) {
                self.write_journal(path, &target, &theirs, Some(sha))?;
                self.link.ws.forget_claims(&target);
            }
            self.retire_pending_twin(pending_path, &target)?;
            self.facts.confirmed.push(attempt_id);
            self.facts
                .confirmed_events
                .extend(read_attempt(&target, None));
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
        Ok(new)
    }

    fn merge_segment(
        &mut self,
        tip: &str,
        path: &str,
        sha: &str,
        local: &BTreeMap<String, String>,
        own: Option<&str>,
    ) -> Result<i64, Error> {
        let replica = path.split('/').nth(1).unwrap_or_default();
        let target = self.link.ws.dir.join(path);
        if local.get(path).map(String::as_str) == Some(sha) {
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

#[cfg(test)]
mod drop_tests;
#[cfg(test)]
mod tests;
