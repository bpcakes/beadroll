//! Merges the remote journals into the local store.

mod bootstrap;

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use beadroll_core::json::Value;
use beadroll_core::projection::Projection;
use beadroll_core::text::newlines;
use beadroll_git::ListedFile;
use beadroll_store::{
    FileMode, Memo, Sourced, Unflushed, WorkspaceLock, complete_prefix, extend_segment, layout,
    pending_files, projection_sourced, read, read_attempt, repair_tail, replica_id, segment_files,
    write_atomic, write_atomic_unflushed,
};

use super::read::HeadListing;
use super::{FetchedHead, Link, MergedTip};
use crate::error::{Error, OWN_CHAIN};
use crate::link::write::BlobUse;
use crate::synchronise::RenameBaseline;
use crate::tx::{Deferred, Spent};

#[cfg(test)]
pub(crate) fn drop_probe(ws: &beadroll_store::Workspace) -> Option<crate::tx::DropProbe> {
    drop_tests::probe(ws)
}

const OWN_FORK: &str = "this machine's journal differs from the published one: the same machine \
                        identity is being used from two places. Give one of them a new identity.";

/// `events/<machine>/claims/<id>.json`, the id of `[0-9a-f-]+`.
pub(super) fn attempt_shaped(path: &str) -> bool {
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

/// `events/<machine>/<digits>.jsonl`.
pub(super) fn segment_shaped(path: &str) -> bool {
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

/// `NAME.fork-<ns>` beside `target`.
fn fork_path(link: &Link<'_>, target: &Path) -> PathBuf {
    let name = target.file_name().unwrap_or_default().to_string_lossy();
    target.with_file_name(format!("{name}.fork-{}", link.ws.settings.clock.real_ns()))
}

/// The filename without its final suffix.
fn stem(path: &Path) -> String {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    match name.rfind('.') {
        Some(at) if at > 0 => name[..at].to_owned(),
        _ => name.into_owned(),
    }
}

/// A completed merge owns the checked state, the head it merged (which its publish is given) and
/// the facts from that same round.
pub(crate) struct Merged {
    pub state: Sourced,
    pub tip: MergedTip,
    pub facts: MergeFacts,
    // Last field: observes destruction after the unused sourced projection, in unit tests only.
    #[cfg(test)]
    _drop_probe: Option<crate::tx::DropProbe>,
}

impl Merged {
    /// Transfers ownership of the checked projection to a live transaction, disarming the
    /// unused-merge drop probe.
    pub(crate) fn into_used_projection(self) -> Projection {
        #[cfg(test)]
        {
            let mut probe = self._drop_probe;
            if let Some(probe) = &mut probe {
                probe.disarm();
            }
        }
        self.state.into_projection()
    }
}

/// A failed reporting merge, carrying any unmodified pre-merge projection out past lock release
/// when local `sync.git` damage occurred before the first write.
pub(crate) struct MergeError {
    pub error: Error,
    pub unwritten: Option<Box<Sourced>>,
}

#[derive(Default)]
pub(crate) struct MergeFacts {
    pub remote_counts: HashMap<String, usize>,
    pub forks: Vec<String>,
    pub confirmed: Vec<String>,
    pub confirmed_events: Vec<Value>,
    /// Pending `.json` twins confirmed during a deferred-cleanup merge, removed by the caller only
    /// after recording commitment and saving the completed merge's remote counts.
    pub confirmed_pending: Vec<PathBuf>,
}

/// Whether `merge_attempt` unlinks confirmed pending `.json` twins immediately or hands their
/// paths to the caller for removal after commitment and remote-count bookkeeping.
#[derive(Clone, Copy, PartialEq, Eq)]
enum PendingCleanup {
    Immediate,
    Deferred,
}

/// Only a running merge can hold partial facts or remember journal writes.
struct Merging<'l, 'w, 'b> {
    link: &'l mut Link<'w>,
    baseline: &'b mut RenameBaseline,
    pending_cleanup: PendingCleanup,
    facts: MergeFacts,
    wrote: bool,
    /// The directories of the journal files the merge wrote, flushed once each at its end: they
    /// are the remote's, which a power loss before then costs the next sync a download of.
    unflushed: Unflushed,
    /// The store's projection as a reporting sync's merge read it before merging, which it goes on
    /// with when it writes nothing and keeps the keys of before its first write.
    found: Option<Sourced>,
}

impl Link<'_> {
    /// Brings in the journals at the head this link `fetched`, checking this machine's chain, and
    /// returns that head as merged, with the number of events received, for [`Link::publish`].
    /// Foreign forks are preserved beside their published replacements; an own fork fails. Pending
    /// attempts found published are confirmed. Under the store lock; a head another link fetched,
    /// or this one before a rebuild, is `IO`.
    /// The public report fields retain this operation's facts, including progress before an error.
    /// Keep this link outside the lock scope: it retains the completed view until its next merge
    /// or destruction, so freeing a large projection need not hold up other writers.
    pub fn merge(
        &mut self,
        lock: &WorkspaceLock<'_>,
        fetched: &FetchedHead,
    ) -> Result<MergedTip, Error> {
        self.require_workspace_lock(lock)?;
        fetched.require_link(self)?;
        let tip = fetched.commit_oid();
        self.retained = Spent::default();
        let mut baseline = RenameBaseline::Skip;
        let mut deferred = Deferred::default();
        let mut merging = Merging::new(self, &mut baseline, PendingCleanup::Immediate);
        let result = merging.run(tip, &mut deferred);
        let facts = merging.facts;
        self.remote_counts = facts.remote_counts;
        self.forks = facts.forks;
        self.confirmed = facts.confirmed;
        self.confirmed_events = facts.confirmed_events;
        match result {
            Ok((state, pulled)) => {
                self.retained = Spent::from_projection(state.into_projection());
                Ok(MergedTip::new(self, fetched.tip(), pulled))
            }
            Err(failed) => {
                if let Some(sourced) = deferred.take_sourced() {
                    self.retained = Spent::from_projection(sourced.into_projection());
                }
                Err(failed.error)
            }
        }
    }

    /// Internal reporting sync rounds receive a completed merge and, on pre-write `sync.git`
    /// damage, any unmodified starting projection to capture keys from only if a retry follows.
    /// Other failure projections are deferred until after unlock.
    pub(crate) fn merge_for_sync(
        &mut self,
        lock: &WorkspaceLock<'_>,
        fetched: &FetchedHead,
        baseline: &mut RenameBaseline,
        deferred: &mut Deferred,
    ) -> Result<Merged, MergeError> {
        if let Err(error) = self
            .require_workspace_lock(lock)
            .and_then(|()| fetched.require_link(self))
        {
            return Err(MergeError {
                error,
                unwritten: None,
            });
        }
        self.merge_internal(fetched, baseline, PendingCleanup::Immediate, deferred)
    }

    /// Internal ownership rounds receive a completed merge whose confirmed pending `.json` twins
    /// are returned in `Merged::facts.confirmed_pending` so the caller can record commitment and
    /// remote counts before unlinking them.
    pub(crate) fn merge_from(
        &mut self,
        lock: &WorkspaceLock<'_>,
        fetched: &FetchedHead,
        deferred: &mut Deferred,
    ) -> Result<Merged, Error> {
        self.require_workspace_lock(lock)?;
        fetched.require_link(self)?;
        let mut baseline = RenameBaseline::Skip;
        match self.merge_internal(fetched, &mut baseline, PendingCleanup::Deferred, deferred) {
            Ok(merged) => Ok(merged),
            Err(failed) => {
                if let Some(unwritten) = failed.unwritten {
                    deferred.push_sourced(self.ws, *unwritten);
                }
                Err(failed.error)
            }
        }
    }

    /// The merge of a head the caller has checked is this link's, under its store lock.
    fn merge_internal(
        &mut self,
        fetched: &FetchedHead,
        baseline: &mut RenameBaseline,
        pending_cleanup: PendingCleanup,
        deferred: &mut Deferred,
    ) -> Result<Merged, MergeError> {
        let mut merging = Merging::new(self, baseline, pending_cleanup);
        let (state, pulled) = match merging.run(fetched.commit_oid(), deferred) {
            Ok(done) => done,
            Err(failed) => {
                // Any pending `.json` twin already verified and installed into `claims/` before
                // the failure must not remain visible as unconfirmed; preserve the merge error.
                for path in &merging.facts.confirmed_pending {
                    let _ = beadroll_store::remove(path);
                }
                return Err(failed);
            }
        };
        let facts = merging.facts;
        Ok(Merged {
            state,
            tip: MergedTip::new(self, fetched.tip(), pulled),
            facts,
            #[cfg(test)]
            _drop_probe: drop_tests::probe(self.ws),
        })
    }
}

impl<'l, 'w, 'b> Merging<'l, 'w, 'b> {
    fn new(
        link: &'l mut Link<'w>,
        baseline: &'b mut RenameBaseline,
        pending_cleanup: PendingCleanup,
    ) -> Self {
        Self {
            link,
            baseline,
            pending_cleanup,
            facts: MergeFacts::default(),
            wrote: false,
            unflushed: Unflushed::new(),
            found: None,
        }
    }

    fn run(
        &mut self,
        tip: Option<&str>,
        deferred: &mut Deferred,
    ) -> Result<(Sourced, i64), MergeError> {
        let plain = |error: Error| MergeError {
            error,
            unwritten: None,
        };
        // the memo as it is now: another bead process may have written it since this link last did
        self.link.memo = Some(Memo::load(self.link.ws));
        self.link.known.before_merge();
        let mut pulled: i64 = 0;
        for path in segment_files(self.link.ws).map_err(|e| plain(e.into()))? {
            repair_tail(self.link.ws, &path).map_err(|e| plain(e.into()))?;
        }
        // the store's projection, with every whole line its segments hold
        self.found = if self.baseline.needs_initial_projection() {
            Some(projection_sourced(self.link.ws).map_err(|e| plain(e.into()))?)
        } else {
            None
        };
        let own = match replica_id(&self.link.ws.settings) {
            Ok(own) => own,
            Err(error) => {
                if let Some(found) = self.found.take() {
                    deferred.push_sourced(self.link.ws, found);
                }
                return Err(plain(error.into()));
            }
        };
        let pending: HashMap<String, PathBuf> = pending_files(self.link.ws)
            .into_iter()
            .map(|path| (stem(&path), path))
            .collect();
        // a merge that fails before it writes, `sync.git` damaged, is retried after a rebuild,
        // which another process may sync the store before: the keys it began with are kept
        pulled += match self.merge_listing(tip, &pending, own.as_deref()) {
            Ok(merged) => merged,
            Err(error) => {
                let unwritten = if matches!(error, Error::SyncRepoDamaged(_)) {
                    self.found.take().map(Box::new)
                } else {
                    if let Some(found) = self.found.take() {
                        deferred.push_sourced(self.link.ws, found);
                    }
                    None
                };
                return Err(MergeError { error, unwritten });
            }
        };
        self.link.save_memo();
        // the store's projection, the records merged applied to it, or the journal replayed
        let merged = match self.found.take() {
            Some(found) if !self.wrote => found,
            _ => projection_sourced(self.link.ws).map_err(|e| plain(e.into()))?,
        };
        if let Some(own) = &own
            && merged.state().chain_breaks().contains_key(own)
        {
            deferred.push_sourced(self.link.ws, merged);
            return Err(plain(Error::JournalFork(OWN_CHAIN.to_owned())));
        }
        Ok((merged, pulled))
    }

    /// Brings in the journals at `tip`: each published file merged into the store's copy, or every
    /// one downloaded into a store that has none, and the directories written in flushed, once
    /// each, before anything is built on them. How many events came in.
    fn merge_listing(
        &mut self,
        tip: Option<&str>,
        pending: &HashMap<String, PathBuf>,
        own: Option<&str>,
    ) -> Result<i64, Error> {
        let mut pulled = 0;
        if let Some(tip) = tip {
            let local = self.link.local_blobs(BlobUse::Comparison)?;
            let HeadListing {
                files: listing,
                subtrees,
            } = self.link.listing(tip)?;
            // the trees this merge vouches for, to the publishes after it
            self.link.known.listed_trees(subtrees);
            if local.is_empty() && pending.is_empty() && self.can_bootstrap(&listing) {
                pulled += self.bootstrap(tip, &listing)?;
            } else {
                for ListedFile {
                    path,
                    oid: sha,
                    kind,
                } in listing
                {
                    let Ok(path) = String::from_utf8(path) else {
                        continue; // a name no bead writes
                    };
                    self.link.known.listed(path.clone(), sha.clone(), kind);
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
            self.link.known.listed_all(tip);
        }
        std::mem::take(&mut self.unflushed).flush(&self.link.ws.settings.failpoints)?;
        Ok(pulled)
    }

    /// Writes `data` to the journal file at `target` (`path` under the store) as published, its
    /// directory flushed at the merge's end: the memo remembers it, and the merge has written.
    fn write_journal(
        &mut self,
        path: &str,
        target: &Path,
        data: &[u8],
        blob: Option<&str>,
    ) -> Result<(), Error> {
        self.before_writing();
        // a file the store held, rewritten (a foreign journal put back, an attempt file): a key
        // can change with no rename either side, and the report compares every one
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

    /// Keeps the keys of the state before the merge's first write to a journal file, which a sync
    /// reports what changed against: taken before anything is written, so that a merge that fails
    /// partway and is retried still reports against the keys before it. A merge that writes nothing
    /// changes no key, and keeps none.
    fn before_writing(&mut self) {
        if self.wrote || !self.baseline.needs_initial_projection() {
            return;
        }
        // moved out of the projection the merge began with, which it does not go on with once it
        // writes (nor once it fails)
        if let Some(found) = self.found.take() {
            self.baseline.capture_before_write(self.link.ws, found);
        }
    }

    /// The journal file at `target` (`path` under the store) was written with `data`: the memo
    /// remembers it, and the merge has written.
    fn wrote(&mut self, path: &str, target: &Path, data: &[u8], blob: Option<&str>) {
        self.wrote = true;
        self.link.memo().wrote(path, target, data, blob);
    }

    /// Removes a confirmed pending `.json` twin immediately or records it for post-bookkeeping
    /// cleanup by an ownership round, once `accepted`, the copy that replaces it, is flushed into
    /// its directory: written in this merge's batch, or by one a crash or a failed flush cut
    /// short, it could otherwise be undone by a power loss that kept the removal, leaving neither.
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

    /// One remote attempt file at `tip`: confirms a pending attempt of ours, copies a new one, or
    /// replaces a local copy that differs (kept beside it). Whether it was new here.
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
            // the remote has our attempt: it counts, whole
            if read(pending_path)? != theirs {
                if target.exists() && read(&target)? == theirs {
                    // a leftover twin of a confirmed attempt; its receipt stays: it was accepted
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
            // an immutable file that differs from the accepted copy was damaged here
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

    /// One remote segment at `tip`: ours extended to it (what it lacks appended), or, when neither
    /// is a prefix of the other, a foreign one replaced (ours kept beside it); our own is a fork.
    /// How many events came in. A segment whose published blob is ours is not read: its lines are
    /// the remembered ones.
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
        // what is written is the published blob itself unless an interrupted line was cut from it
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
                // what ours lacks, appended: the segment stays the file it was (roll-lqjj.2)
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
