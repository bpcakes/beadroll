mod legacy;

use std::collections::BTreeMap;
use std::ffi::OsStr;

use beadroll_core::event::FORMAT;
use beadroll_core::id::ReplicaId;
use beadroll_core::journal::JournalOrder;
use beadroll_core::json::{self, Fields, Format};
use beadroll_core::projection::Projection;
use beadroll_core::published::{JournalPath, MANIFEST};
use beadroll_git::{
    Ended, KillScope, MAX_TREE_ENTRIES, MAX_TREE_PATH_BYTES, MAX_TREE_RAW_BYTES, Oid, PushOutcome,
    RootEntry, blob_tree_id, push_outcome,
};
use beadroll_store::{
    AttemptPayload, Fired, encode_events, hex_token, layout, relative, repair_tail, segment_files,
};

#[cfg(test)]
use legacy::clean_replay_ids;

use super::Link;
use crate::error::Error;
use crate::link::write::BlobUse;
use crate::tx::Deferred;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PublishMode {
    IfChanged,
    Fence,
}

#[derive(Debug)]
pub(crate) enum PublishFailure {
    BeforePush(Error),
    AfterPushStarted(Error),
}

impl From<Error> for PublishFailure {
    fn from(error: Error) -> Self {
        Self::BeforePush(error)
    }
}

impl From<PublishFailure> for Error {
    fn from(failure: PublishFailure) -> Self {
        match failure {
            PublishFailure::BeforePush(error) | PublishFailure::AfterPushStarted(error) => error,
        }
    }
}

type BlobEntries<'a> = Vec<(&'a str, &'a Oid)>;

type Folders<'a> = BTreeMap<ReplicaId, BTreeMap<JournalOrder, BlobEntries<'a>>>;

struct PreparedPending<'a> {
    place: String,
    payload: AttemptPayload<'a>,
    bytes: Vec<u8>,
}

impl<'a> PreparedPending<'a> {
    fn new(ws: &beadroll_store::Workspace, payload: AttemptPayload<'a>) -> Result<Self, Error> {
        Ok(Self {
            place: relative(ws, payload.confirmed(ws).path()),
            bytes: encode_events(payload.events())?,
            payload,
        })
    }
}

struct PreparedBlobs {
    blobs: BTreeMap<String, Oid>,
    remembered: bool,
}

struct BuiltTree {
    tree: Oid,
    manifest: Oid,
    blobs: BTreeMap<String, Oid>,
}

impl Link<'_> {
    fn tree(&mut self, pending: Option<&PreparedPending<'_>>) -> Result<BuiltTree, Error> {
        for path in segment_files(self.ws)? {
            if JournalPath::is_canonical_segment(&relative(self.ws, &path)) {
                repair_tail(self.ws, &path)?;
            }
        }
        let PreparedBlobs {
            mut blobs,
            remembered,
        } = self.blobs(pending)?;
        let reused = self.reused_trees.len();
        let events = match self.events_tree(&blobs) {
            Err(error)
                if (remembered || self.reused_trees.len() > reused)
                    && !error.interrupted()
                    && !matches!(error, Error::SyncRepoDamaged(_) | Error::Validation(_)) =>
            {
                self.forget_blobs();
                self.known.forget_trees();
                blobs = self.blobs(pending)?.blobs;
                self.events_tree(&blobs)?
            }
            built => built?,
        };
        let manifest = Fields::new()
            .with("format", FORMAT)
            .with("workspace", self.ws.id.as_str())
            .into_value();
        let mut manifest = json::write(&manifest, Format::SORTED_ASCII)?;
        manifest.push('\n');
        let manifest_sha = self.blob_of(manifest.into_bytes())?;
        let top = format!("040000 tree {events}\tevents\n100644 blob {manifest_sha}\t{MANIFEST}\n");
        let tree = self.make_tree(top)?;
        Ok(BuiltTree {
            tree,
            manifest: manifest_sha,
            blobs,
        })
    }

    fn blobs(&mut self, pending: Option<&PreparedPending<'_>>) -> Result<PreparedBlobs, Error> {
        let hashed = self.hashed.len();
        let mut blobs = self.local_blobs(BlobUse::Publication)?;
        self.save_memo();
        let remembered = self.hashed.len() - hashed < blobs.len();
        if let Some(pending) = pending {
            let place = &pending.place;
            let blob = self.blob_of(pending.bytes.clone())?;
            if blobs.get(place).is_some_and(|existing| existing != &blob) {
                return Err(Error::Validation(format!(
                    "{place} already exists as an accepted attempt with different contents"
                )));
            }
            blobs.insert(place.clone(), blob);
        }
        Ok(PreparedBlobs { blobs, remembered })
    }

    fn events_tree(&mut self, blobs: &BTreeMap<String, Oid>) -> Result<Oid, Error> {
        let mut folders: Folders<'_> = BTreeMap::new();
        for (path, sha) in blobs {
            let Some(parsed) = JournalPath::canonical(path) else {
                return Err(Error::Validation(format!(
                    "{path} is not a journal segment or an attempt bead publishes"
                )));
            };
            folders
                .entry(parsed.replica)
                .or_default()
                .entry(parsed.kind)
                .or_default()
                .push((parsed.file, sha));
        }
        check_publish_tree_budget(blobs, &folders, MAX_TREE_ENTRIES, MAX_TREE_PATH_BYTES)?;
        let mut rows = String::new();
        for (replica, groups) in &folders {
            let mut entries = blob_entries(
                groups
                    .get(&JournalOrder::Sequenced)
                    .map_or(&[], Vec::as_slice),
            );
            if let Some(claims) = groups.get(&JournalOrder::Attempt) {
                let path = format!("events/{replica}/claims");
                let known = self
                    .known
                    .tree(path.as_bytes())
                    .filter(|oid| blob_tree_id(claims, oid.format()).as_ref() == Some(oid));
                let tree = if let Some(oid) = known {
                    self.reused_trees.push(path);
                    oid.clone()
                } else {
                    self.make_tree(blob_entries(claims))?
                };
                entries.push_str(&format!("040000 tree {tree}\tclaims\n"));
            }
            let tree = self.make_tree(entries)?;
            rows.push_str(&format!("040000 tree {tree}\t{replica}\n"));
        }
        self.make_tree(rows)
    }

    pub(super) fn events_tree_for_board(
        &mut self,
        blobs: &BTreeMap<String, Oid>,
        extras: &[RootEntry],
    ) -> Result<Oid, Error> {
        let mut folders: Folders<'_> = BTreeMap::new();
        for (path, sha) in blobs {
            let Some(parsed) = JournalPath::canonical(path)
                .filter(|parsed| parsed.kind == JournalOrder::Sequenced)
            else {
                return Err(Error::Validation(format!(
                    "{path} is not a canonical board segment"
                )));
            };
            folders
                .entry(parsed.replica)
                .or_default()
                .entry(parsed.kind)
                .or_default()
                .push((parsed.file, sha));
        }
        check_publish_tree_budget_with_extras(
            blobs,
            &folders,
            extras,
            MAX_TREE_ENTRIES,
            MAX_TREE_PATH_BYTES,
        )?;
        let mut rows = String::new();
        for (replica, groups) in &folders {
            let entries = blob_entries(
                groups
                    .get(&JournalOrder::Sequenced)
                    .map_or(&[], Vec::as_slice),
            );
            let tree = self.make_tree(entries)?;
            rows.push_str(&format!("040000 tree {tree}\t{replica}\n"));
        }
        self.make_tree(rows)
    }

    pub fn publish(
        &mut self,
        tip: Option<&Oid>,
        note: &str,
        pending: Option<AttemptPayload<'_>>,
        fence: PublishMode,
    ) -> Result<PushOutcome, Error> {
        self.publish_with_projection(tip, note, pending, fence, None, None)
            .map_err(Error::from)
    }

    pub(crate) fn publish_with_projection(
        &mut self,
        tip: Option<&Oid>,
        note: &str,
        pending: Option<AttemptPayload<'_>>,
        fence: PublishMode,
        projection: Option<&Projection>,
        deferred: Option<&Deferred>,
    ) -> Result<PushOutcome, PublishFailure> {
        self.before_publishing()?;
        let pending = pending
            .map(|payload| PreparedPending::new(self.ws, payload))
            .transpose()?;
        let BuiltTree {
            tree,
            manifest,
            blobs,
        } = self.tree(pending.as_ref())?;
        if let Some(tip) = tip
            && fence == PublishMode::IfChanged
            && (self.tip_tree(tip)? == tree || self.known.matches_listed(tip, &manifest, &blobs))
        {
            self.last_commit = Some(tip.to_owned());
            return Ok(PushOutcome::Ok);
        }
        if let Some(tip) = tip {
            self.check_legacy_predecessors(tip, pending.as_ref(), projection, deferred)?;
        }
        self.push_tree(&tree, tip, note)
    }

    /// Publishes the version at `tip` anew, with nothing added, so that no push that was made on
    /// it before can land.
    pub(crate) fn publish_again(&mut self, tip: &Oid) -> Result<PushOutcome, PublishFailure> {
        self.before_publishing()?;
        let tree = self.tip_tree(tip)?;
        self.push_tree(&tree, Some(tip), "fence")
    }

    fn before_publishing(&self) -> Result<(), PublishFailure> {
        let failpoints = &self.ws.settings.failpoints;
        failpoints.hit("publish.before");
        let Some(Fired::Error(code)) = failpoints.hit("publish.result") else {
            return Ok(());
        };
        let error = Error::injected(code, "publish.result");
        Err(match code {
            beadroll_core::code::Code::RemoteUnreachable => PublishFailure::AfterPushStarted(error),
            _ => PublishFailure::BeforePush(error),
        })
    }

    fn push_tree(
        &mut self,
        tree: &Oid,
        tip: Option<&Oid>,
        note: &str,
    ) -> Result<PushOutcome, PublishFailure> {
        let failpoints = std::sync::Arc::clone(&self.ws.settings.failpoints);
        super::helpers::warm_up(self.helpers.refs.start())?;
        let subject = format!("bead {note} {}", hex_token(12));
        let mut args: Vec<&OsStr> = vec![OsStr::new("commit-tree"), OsStr::new(tree)];
        if let Some(tip) = tip {
            args.extend([OsStr::new("-p"), OsStr::new(tip)]);
        }
        args.extend([OsStr::new("-m"), OsStr::new(&subject)]);
        let commit = self.git_oid(&args, None)?;
        let refspec = format!("{commit}:{}", self.ref_name);
        failpoints.hit("push.before");
        let mut started = false;
        let pushed = self
            .remote_env()?
            .git([
                OsStr::new("push"),
                "--porcelain".as_ref(),
                "--no-verify".as_ref(),
                "--".as_ref(),
                self.remote_name.as_ref(),
                refspec.as_ref(),
            ])
            .timeout(self.ws.settings.net_timeout)
            .reap(KillScope::Client)
            .run_on_start(|| started = true);
        let mut push = match pushed {
            Ok(push) => push,
            Err(error @ beadroll_git::Error::Timeout { .. }) => {
                self.last_error = self.redact_output(&error.to_string());
                return Ok(PushOutcome::Uncertain);
            }
            Err(error) if started => return Err(PublishFailure::AfterPushStarted(error.into())),
            Err(error) => return Err(PublishFailure::BeforePush(error.into())),
        };
        let mut judged = push_outcome(push.ended, &push.stdout, &push.stderr, &refspec);
        if failpoints.hit("push.reply") == Some(Fired::FailReply) && judged.0 == PushOutcome::Ok {
            push.ended = Ended::Exit(1);
            push.stdout.clear();
            push.stderr = b"connection closed after remote accepted".to_vec();
            judged = push_outcome(push.ended, &push.stdout, &push.stderr, &refspec);
        }
        let (outcome, said) = judged;
        if outcome == PushOutcome::Ok {
            // The push already succeeded on the remote; keep local ref bookkeeping best-effort.
            let _ = self.keep_published(&commit);
            self.last_commit = Some(commit);
            failpoints.hit("push.after-ok");
            return Ok(PushOutcome::Ok);
        }
        self.last_error = self.redact_output(&said);
        Ok(outcome)
    }
}

#[cfg(test)]
fn published_tree_size(
    blobs: &BTreeMap<String, Oid>,
    folders: &Folders<'_>,
) -> Option<(usize, usize)> {
    published_tree_size_with_extras(blobs, folders, &[])
}

pub(crate) fn published_tree_size_with_extras(
    blobs: &BTreeMap<String, Oid>,
    folders: &Folders<'_>,
    extras: &[RootEntry],
) -> Option<(usize, usize)> {
    // Top-level entries: "events/" directory + "manifest.json" blob.
    let mut entries = 2usize;
    let mut path_bytes = (layout::EVENTS.len() + 1) + MANIFEST.len();
    for (replica, groups) in folders {
        entries = entries.checked_add(1)?;
        let replica_dir_bytes = layout::EVENTS
            .len()
            .checked_add(1)?
            .checked_add(replica.as_str().len())?
            .checked_add(1)?;
        path_bytes = path_bytes.checked_add(replica_dir_bytes)?;
        if groups.contains_key(&JournalOrder::Attempt) {
            entries = entries.checked_add(1)?;
            let claims_dir_bytes = replica_dir_bytes
                .checked_add(layout::CLAIMS.len())?
                .checked_add(1)?;
            path_bytes = path_bytes.checked_add(claims_dir_bytes)?;
        }
    }
    for path in blobs.keys() {
        entries = entries.checked_add(1)?;
        path_bytes = path_bytes.checked_add(path.len())?;
    }
    for extra in extras {
        entries = entries.checked_add(extra.walked_entries)?;
        path_bytes = path_bytes.checked_add(extra.walked_path_bytes)?;
    }
    Some((entries, path_bytes))
}

fn check_publish_tree_budget(
    blobs: &BTreeMap<String, Oid>,
    folders: &Folders<'_>,
    max_entries: usize,
    max_path_bytes: usize,
) -> Result<(), Error> {
    let over_budget = match published_tree_size_with_extras(blobs, folders, &[]) {
        Some((entries, path_bytes)) => entries > max_entries || path_bytes > max_path_bytes,
        None => true,
    };
    if over_budget {
        return Err(Error::Validation(format!(
            "refusing to publish: the journal tree exceeds the maximum tree listing size \
             ({max_entries} entries or {max_path_bytes} path bytes) that bead readers accept"
        )));
    }
    Ok(())
}

fn raw_tree_entry_bytes(mode_len: usize, name_len: usize, hash_bytes: usize) -> Option<usize> {
    mode_len
        .checked_add(1)?
        .checked_add(name_len)?
        .checked_add(1)?
        .checked_add(hash_bytes)
}

fn octal_mode_len(mut mode: u32) -> usize {
    if mode == 0 {
        return 1;
    }
    let mut digits = 0usize;
    while mode > 0 {
        digits += 1;
        mode >>= 3;
    }
    digits
}

fn published_tree_raw_bytes(
    blobs: &BTreeMap<String, Oid>,
    folders: &Folders<'_>,
    extras: &[RootEntry],
) -> Option<usize> {
    let hash_bytes = blobs
        .values()
        .next()
        .or_else(|| extras.first().map(|e| &e.oid))
        .map_or(20, |oid| oid.format().raw_len());
    let mut raw = raw_tree_entry_bytes(5, layout::EVENTS.len(), hash_bytes)?
        .checked_add(raw_tree_entry_bytes(6, MANIFEST.len(), hash_bytes)?)?;
    for extra in extras {
        raw = raw
            .checked_add(raw_tree_entry_bytes(
                octal_mode_len(extra.mode),
                extra.name.len(),
                hash_bytes,
            )?)?
            .checked_add(extra.walked_raw_bytes)?;
    }
    for (replica, groups) in folders {
        raw = raw.checked_add(raw_tree_entry_bytes(5, replica.as_str().len(), hash_bytes)?)?;
        if groups.contains_key(&JournalOrder::Attempt) {
            raw = raw.checked_add(raw_tree_entry_bytes(5, layout::CLAIMS.len(), hash_bytes)?)?;
        }
        for entries in groups.values() {
            for (name, _) in entries {
                raw = raw.checked_add(raw_tree_entry_bytes(6, name.len(), hash_bytes)?)?;
            }
        }
    }
    Some(raw)
}

pub(crate) fn check_publish_tree_budget_with_extras(
    blobs: &BTreeMap<String, Oid>,
    folders: &Folders<'_>,
    extras: &[RootEntry],
    max_entries: usize,
    max_path_bytes: usize,
) -> Result<(), Error> {
    let over_budget = match (
        published_tree_size_with_extras(blobs, folders, extras),
        published_tree_raw_bytes(blobs, folders, extras),
    ) {
        (Some((entries, path_bytes)), Some(raw_bytes)) => {
            entries > max_entries || path_bytes > max_path_bytes || raw_bytes > MAX_TREE_RAW_BYTES
        }
        _ => true,
    };
    if over_budget {
        return Err(Error::Validation(format!(
            "refusing to publish: the journal tree exceeds the maximum tree listing size \
             ({max_entries} entries, {max_path_bytes} path bytes, or {MAX_TREE_RAW_BYTES} raw \
             tree bytes) that bead readers accept"
        )));
    }
    Ok(())
}

fn blob_entries(entries: &[(&str, &Oid)]) -> String {
    entries
        .iter()
        .map(|(name, oid)| format!("100644 blob {oid}\t{name}\n"))
        .collect()
}

#[cfg(test)]
mod tests;
