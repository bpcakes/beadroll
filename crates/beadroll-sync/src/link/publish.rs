use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::ffi::OsStr;

use beadroll_core::event::FORMAT;
use beadroll_core::id::EventId;
use beadroll_core::journal::Journal;
use beadroll_core::json::{self, Fields, Format, Value};
use beadroll_core::published::{JournalKind, JournalPath};
use beadroll_core::state::State;
use beadroll_core::text::repr_str;
use beadroll_git::{
    Ended, KillScope, MAX_TREE_ENTRIES, MAX_TREE_PATH_BYTES, PushOutcome, blob_tree_id,
    push_outcome,
};
use beadroll_store::{
    Fired, encode_events, hex_token, layout, load_journal_strict, relative, repair_tail,
    segment_files, validated_attempt_path,
};

use super::Link;
use super::helpers::TreeBatch;
use super::known::{LegacyBlob, collect_legacy_blobs};
use crate::error::Error;
use crate::link::write::BlobUse;
use crate::tx::{Deferred, HeldJournal};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PublishMode {
    IfChanged,
    Fence,
}

type BlobEntries<'a> = Vec<(&'a str, &'a str)>;

struct PreparedPending {
    place: String,
    replica: String,
    bytes: Vec<u8>,
}

struct PreparedBlobs {
    blobs: BTreeMap<String, String>,
    remembered: bool,
    prepared_pending: Option<PreparedPending>,
}

struct BuiltTree {
    tree: String,
    manifest: String,
    blobs: BTreeMap<String, String>,
    prepared_pending: Option<PreparedPending>,
}

impl Link<'_> {
    fn tree(&mut self, pending: &[Value]) -> Result<BuiltTree, Error> {
        let mut trees = self.helpers.trees(&self.env);
        for path in segment_files(self.ws)? {
            if JournalPath::is_canonical_segment(&relative(self.ws, &path)) {
                repair_tail(self.ws, &path)?;
            }
        }
        let PreparedBlobs {
            mut blobs,
            remembered,
            mut prepared_pending,
        } = self.blobs(pending)?;
        let reused = self.reused_trees.len();
        let events = match self.events_tree(&mut trees, &blobs) {
            Err(error)
                if (remembered || self.reused_trees.len() > reused)
                    && !matches!(error, Error::SyncRepoDamaged(_) | Error::Validation(_)) =>
            {
                self.forget_blobs();
                self.known.forget_trees();
                let refreshed = self.blobs(pending)?;
                blobs = refreshed.blobs;
                prepared_pending = refreshed.prepared_pending;
                trees.retry(&self.env);
                self.events_tree(&mut trees, &blobs)?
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
        let top =
            format!("040000 tree {events}\tevents\n100644 blob {manifest_sha}\tmanifest.json\n");
        let tree = self.make_tree(&mut trees, top)?;
        Ok(BuiltTree {
            tree,
            manifest: manifest_sha,
            blobs,
            prepared_pending,
        })
    }

    fn blobs(&mut self, pending: &[Value]) -> Result<PreparedBlobs, Error> {
        let hashed = self.hashed.len();
        let mut blobs = self.local_blobs(BlobUse::Publication)?;
        self.save_memo();
        let remembered = self.hashed.len() - hashed < blobs.len();
        let mut prepared_pending = None;
        if !pending.is_empty() {
            let target = validated_attempt_path(self.ws, pending)?;
            let place = relative(self.ws, target.path());
            let replica = target.replica().unwrap_or_default().to_owned();
            let bytes = encode_events(pending)?;
            let blob = self.blob_of(bytes.clone())?;
            if blobs.get(&place).is_some_and(|existing| existing != &blob) {
                return Err(Error::Validation(format!(
                    "{place} already exists as an accepted attempt with different contents"
                )));
            }
            blobs.insert(place.clone(), blob);
            prepared_pending = Some(PreparedPending {
                place,
                replica,
                bytes,
            });
        }
        Ok(PreparedBlobs {
            blobs,
            remembered,
            prepared_pending,
        })
    }

    fn events_tree(
        &mut self,
        trees: &mut TreeBatch,
        blobs: &BTreeMap<String, String>,
    ) -> Result<String, Error> {
        let mut folders: BTreeMap<&str, BTreeMap<&str, BlobEntries<'_>>> = BTreeMap::new();
        for (path, sha) in blobs {
            let Some(parsed) = JournalPath::canonical(path) else {
                return Err(Error::Validation(format!(
                    "{path} is not a journal segment or an attempt bead publishes"
                )));
            };
            let group = match parsed.kind {
                JournalKind::Segment => "",
                JournalKind::Attempt => layout::CLAIMS,
            };
            folders
                .entry(parsed.replica)
                .or_default()
                .entry(group)
                .or_default()
                .push((parsed.file, sha));
        }
        check_publish_tree_budget(blobs, &folders, MAX_TREE_ENTRIES, MAX_TREE_PATH_BYTES)?;
        let mut rows = String::new();
        for (replica, groups) in &folders {
            let mut entries = blob_entries(groups.get("").map_or(&[], Vec::as_slice));
            if let Some(claims) = groups.get(layout::CLAIMS) {
                let path = format!("events/{replica}/claims");
                let known = self
                    .known
                    .tree(path.as_bytes())
                    .filter(|oid| blob_tree_id(claims, oid.len()).as_ref() == Some(oid));
                let tree = if let Some(oid) = known {
                    self.reused_trees.push(path);
                    oid.clone()
                } else {
                    self.make_tree(trees, blob_entries(claims))?
                };
                entries.push_str(&format!("040000 tree {tree}\tclaims\n"));
            }
            let tree = self.make_tree(trees, entries)?;
            rows.push_str(&format!("040000 tree {tree}\t{replica}\n"));
        }
        self.make_tree(trees, rows)
    }

    pub fn publish(
        &mut self,
        tip: Option<&str>,
        note: &str,
        pending: &[Value],
        fence: PublishMode,
    ) -> Result<PushOutcome, Error> {
        self.publish_with_state(tip, note, pending, fence, None, None)
    }

    pub(crate) fn publish_with_state(
        &mut self,
        tip: Option<&str>,
        note: &str,
        pending: &[Value],
        fence: PublishMode,
        state: Option<&State>,
        deferred: Option<&Deferred>,
    ) -> Result<PushOutcome, Error> {
        let failpoints = std::sync::Arc::clone(&self.ws.settings.failpoints);
        failpoints.hit("publish.before");
        if let Some(Fired::Error(code)) = failpoints.hit("publish.result") {
            return Err(Error::injected(code, "publish.result"));
        }
        let BuiltTree {
            tree,
            manifest,
            blobs,
            prepared_pending,
        } = self.tree(pending)?;
        if let Some(tip) = tip
            && fence == PublishMode::IfChanged
            && (self.tip_tree(tip)? == tree || self.known.matches_listed(tip, &manifest, &blobs))
        {
            self.last_commit = Some(tip.to_owned());
            return Ok(PushOutcome::Ok);
        }
        if let Some(tip) = tip {
            self.check_legacy_predecessors(
                tip,
                pending,
                prepared_pending.as_ref(),
                state,
                deferred,
            )?;
        }
        self.ready_refs();
        let subject = format!("bead {note} {}", hex_token(12));
        let mut args: Vec<&OsStr> = vec![OsStr::new("commit-tree"), OsStr::new(&tree)];
        if let Some(tip) = tip {
            args.extend([OsStr::new("-p"), OsStr::new(tip)]);
        }
        args.extend([OsStr::new("-m"), OsStr::new(&subject)]);
        let commit = self.git(&args, None)?;
        let refspec = format!("{commit}:{}", self.ref_name);
        failpoints.hit("push.before");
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
            .run();
        let mut push = match pushed {
            Ok(push) => push,
            Err(error @ beadroll_git::Error::Timeout { .. }) => {
                self.last_error = error.to_string();
                return Ok(PushOutcome::Uncertain);
            }
            Err(error) => return Err(error.into()),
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
            self.keep_published(&commit);
            self.last_commit = Some(commit);
            failpoints.hit("push.after-ok");
            return Ok(PushOutcome::Ok);
        }
        self.last_error = said;
        Ok(outcome)
    }

    fn legacy_entries_at(&mut self, tip: &str) -> Result<Vec<LegacyBlob>, Error> {
        if self.known.listed_tip() == Some(tip) {
            return Ok(self.known.legacy_blobs().to_vec());
        }
        let listing = self.walk_tip(tip)?;
        Ok(collect_legacy_blobs(&listing.files))
    }

    fn check_legacy_predecessors(
        &mut self,
        tip: &str,
        pending: &[Value],
        prepared_pending: Option<&PreparedPending>,
        state: Option<&State>,
        deferred: Option<&Deferred>,
    ) -> Result<(), Error> {
        let legacy_files = self.legacy_entries_at(tip)?;
        if legacy_files.is_empty() {
            return Ok(());
        }
        if let Some(state) = state
            && state.has_no_unresolved_deps()
            && pending_deps_resolved(state, pending)
        {
            return Ok(());
        }
        let loaded = load_journal_strict(self.ws)?;
        let mut canonical = HeldJournal::new(loaded.journal, deferred);
        let mut extra_deps = loaded.ignored_attempt_deps;
        if let Some(prepared) = prepared_pending
            && let Some(envelopes) = canonical.journal.add_attempt_collecting_unadmitted(
                &prepared.bytes,
                &prepared.replica,
                &prepared.place,
            )
        {
            extra_deps.extend(envelopes.deps);
        }
        let unresolved = {
            let settled = canonical.journal.settled_view();
            let mut missing = settled.unresolved_deps();
            for dep in extra_deps {
                if settled.event(dep).is_none() {
                    missing.insert(dep);
                }
            }
            missing
        };
        drop(canonical);
        if unresolved.is_empty() {
            return Ok(());
        }
        let (required_ids, legacy_paths) =
            self.find_legacy_predecessors(tip, &legacy_files, &unresolved, deferred)?;
        if required_ids.is_empty() {
            return Ok(());
        }
        let shown_ids = summarize_items(&required_ids, 3);
        let quoted_paths: Vec<String> = legacy_paths.iter().map(|path| repr_str(path)).collect();
        let shown_paths = summarize_items(&quoted_paths, 3);
        let (shown_ref, url) = (&self.ref_name, self.url_text());
        Err(Error::RemoteDamaged(format!(
            "refusing to publish {shown_ref} on {url} over {tip}: publishing only canonical \
             replica folders would remove legacy journal file(s) ({shown_paths}) required as \
             causal predecessor(s) ({shown_ids}) by canonical events; retrying will not help. \
             Preserve {tip} and migrate or resolve those legacy dependencies before publishing \
             again"
        )))
    }

    fn find_legacy_predecessors(
        &mut self,
        tip: &str,
        legacy_files: &[LegacyBlob],
        unresolved: &BTreeSet<EventId>,
        deferred: Option<&Deferred>,
    ) -> Result<(Vec<String>, BTreeSet<String>), Error> {
        let mut legacy = HeldJournal::new(Journal::new(), deferred);
        let mut unadmitted_legacy: BTreeMap<EventId, BTreeSet<String>> = BTreeMap::new();
        for entry in legacy_files {
            let bytes = self.blob(tip, &entry.oid)?;
            match entry.kind {
                JournalKind::Segment => {
                    legacy
                        .journal
                        .add_segment(&bytes, &entry.replica, &entry.path);
                }
                JournalKind::Attempt => {
                    if let Some(envelopes) = legacy.journal.add_attempt_collecting_unadmitted(
                        &bytes,
                        &entry.replica,
                        &entry.path,
                    ) {
                        for id in envelopes.ids {
                            unadmitted_legacy
                                .entry(id)
                                .or_default()
                                .insert(entry.path.clone());
                        }
                    }
                }
            }
        }
        let settled = legacy.journal.settled_view();
        let mut required_ids = Vec::new();
        let mut legacy_paths = BTreeSet::new();
        for dep in unresolved {
            let mut found = false;
            if let Some(event) = settled.event(*dep) {
                found = true;
                legacy_paths.insert(event.origin().to_owned());
                if let Some(variants) = settled.quarantined().get(dep) {
                    for variant in variants {
                        legacy_paths.insert(variant.origin().to_owned());
                    }
                }
            }
            if let Some(paths) = unadmitted_legacy.get(dep) {
                found = true;
                legacy_paths.extend(paths.iter().cloned());
            }
            if found {
                required_ids.push(dep.to_string());
            }
        }
        Ok((required_ids, legacy_paths))
    }
}

fn pending_deps_resolved(state: &State, pending: &[Value]) -> bool {
    let mut pending_ids = HashSet::with_capacity(pending.len());
    for event in pending {
        let Some(id) = event
            .get("id")
            .and_then(Value::as_str)
            .and_then(EventId::parse)
        else {
            return false;
        };
        if state.contains_event(id) || !pending_ids.insert(id) {
            return false;
        }
        let Some(Value::Array(deps)) = event.get("deps") else {
            return false;
        };
        for dep in deps.iter() {
            let Some(dep_id) = dep.as_str().and_then(EventId::parse) else {
                return false;
            };
            if !state.contains_event(dep_id) && !pending_ids.contains(&dep_id) {
                return false;
            }
        }
    }
    true
}

fn published_tree_size(
    blobs: &BTreeMap<String, String>,
    folders: &BTreeMap<&str, BTreeMap<&str, BlobEntries<'_>>>,
) -> Option<(usize, usize)> {
    // Top-level entries: "events/" directory + "manifest.json" blob.
    let mut entries = 2usize;
    let mut path_bytes = (layout::EVENTS.len() + 1) + "manifest.json".len();
    for (replica, groups) in folders {
        entries = entries.checked_add(1)?;
        let replica_dir_bytes = layout::EVENTS
            .len()
            .checked_add(1)?
            .checked_add(replica.len())?
            .checked_add(1)?;
        path_bytes = path_bytes.checked_add(replica_dir_bytes)?;
        if groups.contains_key(layout::CLAIMS) {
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
    Some((entries, path_bytes))
}

fn check_publish_tree_budget(
    blobs: &BTreeMap<String, String>,
    folders: &BTreeMap<&str, BTreeMap<&str, BlobEntries<'_>>>,
    max_entries: usize,
    max_path_bytes: usize,
) -> Result<(), Error> {
    let over_budget = match published_tree_size(blobs, folders) {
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

fn summarize_items(items: &[String], limit: usize) -> String {
    if items.len() <= limit {
        return items.join(", ");
    }
    let head = items[..limit].join(", ");
    let more = items.len() - limit;
    format!("{head}, and {more} more")
}

fn blob_entries(entries: &[(&str, &str)]) -> String {
    entries
        .iter()
        .map(|(name, oid)| format!("100644 blob {oid}\t{name}\n"))
        .collect()
}

#[cfg(test)]
mod tests;
