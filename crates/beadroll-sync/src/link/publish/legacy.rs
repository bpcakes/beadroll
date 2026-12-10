use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use beadroll_core::id::EventId;
use beadroll_core::journal::{Journal, LegacyDigester, LegacyRecordKind, LegacyRecordMatch};
use beadroll_core::json::Value;
use beadroll_core::published::JournalKind;
use beadroll_core::state::State;
use beadroll_core::text::repr_str;
use beadroll_git::MAX_TREE_RAW_BYTES;
use beadroll_store::load_journal_strict_into;

use super::PreparedPending;
use crate::error::Error;
use crate::link::Link;
use crate::link::known::{LegacyBlob, collect_legacy_blobs};
use crate::link::read::BoundedBlob;
use crate::tx::{Deferred, HeldJournal};

pub(super) const MAX_LEGACY_SCAN_BYTES: usize = MAX_TREE_RAW_BYTES;

#[derive(Default)]
struct ScannedBlob {
    by_writer: HashMap<String, Vec<EventId>>,
}

#[derive(Default)]
struct DepEvidence {
    own_path: Option<String>,
    invalid_path: Option<String>,
    first_digest: Option<([u64; 2], String)>,
    conflict_path: Option<String>,
    unadmitted_path: Option<String>,
}

impl DepEvidence {
    fn record_digest(&mut self, digest: [u64; 2], path: &str) {
        match &self.first_digest {
            None => self.first_digest = Some((digest, path.to_owned())),
            Some((first, _)) if *first != digest => {
                self.conflict_path.get_or_insert_with(|| path.to_owned());
            }
            Some(_) => {}
        }
    }

    fn collect_required(
        &self,
        canonical_digest: Option<[u64; 2]>,
        paths: &mut BTreeSet<String>,
    ) -> bool {
        let mut found = false;
        if let Some(conflict) = &self.conflict_path {
            found = true;
            if let Some(own) = &self.own_path {
                paths.insert(own.clone());
            }
            if let Some((_, first)) = &self.first_digest {
                paths.insert(first.clone());
            }
            paths.insert(conflict.clone());
        } else if let Some(own) = &self.own_path {
            found = true;
            paths.insert(own.clone());
        } else if let Some(invalid) = &self.invalid_path {
            found = true;
            paths.insert(invalid.clone());
        } else if let Some(canonical_digest) = canonical_digest
            && let Some((legacy_digest, path)) = &self.first_digest
            && *legacy_digest != canonical_digest
        {
            found = true;
            paths.insert(path.clone());
        }
        if let Some(unadmitted) = &self.unadmitted_path {
            found = true;
            paths.insert(unadmitted.clone());
        }
        found
    }
}

impl Link<'_> {
    fn legacy_entries_at(&mut self, tip: &str) -> Result<Vec<LegacyBlob>, Error> {
        if self.known.listed_tip() == Some(tip) {
            return Ok(self.known.legacy_blobs().to_vec());
        }
        let listing = self.walk_tip(tip)?;
        Ok(collect_legacy_blobs(&listing.files))
    }

    pub(super) fn check_legacy_predecessors(
        &mut self,
        tip: &str,
        pending: &[Value],
        prepared_pending: Option<&PreparedPending>,
        state: Option<&State>,
        deferred: Option<&Deferred>,
    ) -> Result<(), Error> {
        self.check_legacy_predecessors_with_limit(
            tip,
            pending,
            prepared_pending,
            state,
            deferred,
            MAX_LEGACY_SCAN_BYTES,
        )
    }

    pub(super) fn check_legacy_predecessors_with_limit(
        &mut self,
        tip: &str,
        pending: &[Value],
        prepared_pending: Option<&PreparedPending>,
        state: Option<&State>,
        deferred: Option<&Deferred>,
        max_scan_bytes: usize,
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
        let mut canonical = HeldJournal::new(Journal::new(), deferred);
        let mut extra_deps = load_journal_strict_into(self.ws, &mut canonical.journal)?;
        if let Some(prepared) = prepared_pending
            && let Some(envelopes) = canonical.journal.add_attempt_collecting_unadmitted(
                &prepared.bytes,
                &prepared.replica,
                &prepared.place,
            )
        {
            extra_deps.extend(envelopes.deps);
        }
        let (unresolved, canonical_unplaced) = {
            let settled = canonical.journal.settled_view();
            let mut missing = settled.unresolved_deps();
            for dep in extra_deps {
                if settled.event(dep).is_none() {
                    missing.insert(dep);
                }
            }
            let mut unplaced = BTreeMap::new();
            for dep in &missing {
                if let Some(event) = settled.unplaced_event(*dep) {
                    unplaced.insert(*dep, event.content_digest());
                }
            }
            (missing, unplaced)
        };
        let digester = canonical.journal.legacy_digester();
        drop(canonical);
        if unresolved.is_empty() {
            return Ok(());
        }
        let (required_ids, legacy_paths) = self.find_legacy_predecessors(
            tip,
            &legacy_files,
            &unresolved,
            &canonical_unplaced,
            &digester,
            max_scan_bytes,
        )?;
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
        canonical_unplaced: &BTreeMap<EventId, [u64; 2]>,
        digester: &LegacyDigester,
        max_scan_bytes: usize,
    ) -> Result<(Vec<String>, BTreeSet<String>), Error> {
        let mut evidence: BTreeMap<EventId, DepEvidence> = BTreeMap::new();
        let mut scanned: HashMap<(&str, JournalKind), ScannedBlob> = HashMap::new();
        let mut scanned_bytes = 0usize;
        for entry in legacy_files {
            if let Some(cached) = scanned.get_mut(&(entry.oid.as_str(), entry.kind)) {
                if let Some(ids) = cached.by_writer.remove(&entry.replica) {
                    for id in ids {
                        evidence
                            .entry(id)
                            .or_default()
                            .own_path
                            .get_or_insert_with(|| entry.path.clone());
                    }
                }
                continue;
            }
            let remaining = max_scan_bytes.saturating_sub(scanned_bytes);
            let bytes = match self.blob_bounded(tip, &entry.oid, remaining)? {
                BoundedBlob::Bytes(bytes) => bytes,
                BoundedBlob::TooLarge => {
                    return Err(self.legacy_scan_too_large(tip, max_scan_bytes));
                }
            };
            scanned_bytes += bytes.len();
            let matches = match entry.kind {
                JournalKind::Segment => digester.scan_segment(&bytes, unresolved),
                JournalKind::Attempt => digester.scan_attempt(&bytes, unresolved),
            };
            drop(bytes);
            let mut cached = ScannedBlob::default();
            for LegacyRecordMatch { id, kind } in matches {
                let dep = evidence.entry(id).or_default();
                match kind {
                    LegacyRecordKind::Unadmitted => {
                        dep.unadmitted_path
                            .get_or_insert_with(|| entry.path.clone());
                    }
                    LegacyRecordKind::Invalid { digest, .. } => {
                        dep.invalid_path.get_or_insert_with(|| entry.path.clone());
                        dep.record_digest(digest, &entry.path);
                    }
                    LegacyRecordKind::Valid { writer, digest } => {
                        dep.record_digest(digest, &entry.path);
                        if writer == entry.replica {
                            dep.own_path.get_or_insert_with(|| entry.path.clone());
                        } else {
                            cached.by_writer.entry(writer).or_default().push(id);
                        }
                    }
                }
            }
            scanned.insert((entry.oid.as_str(), entry.kind), cached);
        }
        let mut required_ids = Vec::new();
        let mut legacy_paths = BTreeSet::new();
        for dep in unresolved {
            if evidence.get(dep).is_some_and(|item| {
                item.collect_required(canonical_unplaced.get(dep).copied(), &mut legacy_paths)
            }) {
                required_ids.push(dep.to_string());
            }
        }
        Ok((required_ids, legacy_paths))
    }

    fn legacy_scan_too_large(&self, tip: &str, max_scan_bytes: usize) -> Error {
        Error::GitError(format!(
            "refusing to publish {} on {} over {tip}: checking legacy journal files for \
             unresolved causal predecessors exceeds the legacy scan limit ({max_scan_bytes} \
             bytes); preserve {tip} and migrate or resolve those legacy dependencies before \
             publishing again",
            self.ref_name,
            self.url_text()
        ))
    }
}

pub(super) fn pending_deps_resolved(state: &State, pending: &[Value]) -> bool {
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

fn summarize_items(items: &[String], limit: usize) -> String {
    if items.len() <= limit {
        return items.join(", ");
    }
    let head = items[..limit].join(", ");
    let more = items.len() - limit;
    format!("{head}, and {more} more")
}

#[cfg(test)]
mod tests;
