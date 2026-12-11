use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap};

use beadroll_core::id::EventId;
use beadroll_core::journal::{Journal, LegacyDigester, LegacyRecordKind, LegacyRecordMatch};
use beadroll_core::json::Value;
use beadroll_core::op::Op;
use beadroll_core::projection::Projection;
use beadroll_core::published::JournalKind;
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

#[derive(Clone, Copy)]
enum CanonicalRecord {
    Placed { digest: [u64; 2] },
    Other { digest: [u64; 2] },
}

impl CanonicalRecord {
    fn digest(self) -> [u64; 2] {
        match self {
            Self::Placed { digest } | Self::Other { digest } => digest,
        }
    }
}

#[derive(Default)]
struct DepEvidence<'a> {
    own_segment_path: Option<&'a str>,
    own_attempt_path: Option<&'a str>,
    invalid_path: Option<&'a str>,
    first_digest: Option<([u64; 2], &'a str)>,
    conflict_path: Option<&'a str>,
    unadmitted_path: Option<&'a str>,
}

impl<'a> DepEvidence<'a> {
    fn record_own(&mut self, kind: JournalKind, path: &'a str) {
        match kind {
            JournalKind::Segment => {
                self.own_segment_path.get_or_insert(path);
            }
            JournalKind::Attempt => {
                self.own_attempt_path.get_or_insert(path);
            }
        }
    }

    fn record_digest(&mut self, digest: [u64; 2], path: &'a str) {
        match &self.first_digest {
            None => self.first_digest = Some((digest, path)),
            Some((first, _)) if *first != digest => {
                self.conflict_path.get_or_insert(path);
            }
            Some(_) => {}
        }
    }

    fn collect_required(
        &self,
        canonical: Option<CanonicalRecord>,
        paths: &mut BTreeSet<&'a str>,
    ) -> bool {
        let mut found = false;
        if let Some(conflict) = &self.conflict_path {
            found = true;
            if let Some(own) = &self.own_segment_path {
                paths.insert(*own);
            }
            if let Some(own) = &self.own_attempt_path {
                paths.insert(*own);
            }
            if let Some((_, first)) = &self.first_digest {
                paths.insert(*first);
            }
            paths.insert(*conflict);
        } else if let Some(own) = &self.own_segment_path {
            found = true;
            paths.insert(*own);
        } else if let Some(own) = &self.own_attempt_path {
            let identical_placed = matches!(canonical, Some(CanonicalRecord::Placed { digest })
                if self.first_digest.is_some_and(|(legacy_digest, _)| legacy_digest == digest));
            if !identical_placed {
                found = true;
                paths.insert(*own);
            }
        } else if let Some(invalid) = &self.invalid_path {
            found = true;
            paths.insert(*invalid);
        } else if let Some(canonical_digest) = canonical.map(CanonicalRecord::digest)
            && let Some((legacy_digest, path)) = &self.first_digest
            && *legacy_digest != canonical_digest
        {
            found = true;
            paths.insert(*path);
        }
        if let Some(unadmitted) = &self.unadmitted_path {
            found = true;
            paths.insert(*unadmitted);
        }
        found
    }
}

struct CanonicalHistory {
    wanted: BTreeSet<EventId>,
    records: HashMap<EventId, CanonicalRecord>,
}

impl CanonicalHistory {
    fn load(
        ws: &beadroll_store::Workspace,
        journal: &mut Journal,
        pending: Option<&PreparedPending>,
    ) -> Result<Self, Error> {
        let mut ids = load_journal_strict_into(ws, journal)?;
        if let Some(prepared) = pending
            && let Some(envelopes) = journal.add_attempt_collecting_unadmitted(
                &prepared.bytes,
                &prepared.replica,
                &prepared.place,
            )
        {
            ids.extend(envelopes.deps);
        }
        let settled = journal.settled_view();
        ids.extend(settled.unresolved_deps());
        let mut records = HashMap::new();
        for record in settled.records() {
            let id = record.id();
            ids.insert(id);
            records.entry(id).or_insert_with(|| {
                let placed = settled
                    .event(id)
                    .is_some_and(|event| !matches!(event.op(), Op::Invalid | Op::Quarantined))
                    && !settled.quarantined().contains_key(&id);
                if placed {
                    CanonicalRecord::Placed {
                        digest: record.content_digest(),
                    }
                } else {
                    CanonicalRecord::Other {
                        digest: record.content_digest(),
                    }
                }
            });
        }
        Ok(Self {
            wanted: ids,
            records,
        })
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
        projection: Option<&Projection>,
        deferred: Option<&Deferred>,
    ) -> Result<(), Error> {
        self.check_legacy_predecessors_with_limit(
            tip,
            pending,
            prepared_pending,
            projection,
            deferred,
            MAX_LEGACY_SCAN_BYTES,
        )
    }

    pub(super) fn check_legacy_predecessors_with_limit(
        &mut self,
        tip: &str,
        pending: &[Value],
        prepared_pending: Option<&PreparedPending>,
        projection: Option<&Projection>,
        deferred: Option<&Deferred>,
        max_scan_bytes: usize,
    ) -> Result<(), Error> {
        let legacy_files = self.legacy_entries_at(tip)?;
        if legacy_files.is_empty() {
            return Ok(());
        }
        let mut journal = HeldJournal::new(Journal::new(), deferred);
        let digester = journal.journal.legacy_digester();
        let clean = projection.and_then(|p| clean_replay_ids(p, pending));
        let (wanted, canonical) = if let Some(ids) = clean {
            (ids, None)
        } else {
            let history = CanonicalHistory::load(self.ws, &mut journal.journal, prepared_pending)?;
            (Cow::Owned(history.wanted), Some(history.records))
        };
        let evidence = self.scan_legacy(tip, &legacy_files, &wanted, &digester, max_scan_bytes)?;
        if evidence.is_empty() {
            return Ok(());
        }
        let records = match canonical {
            Some(records) => records,
            None => {
                CanonicalHistory::load(self.ws, &mut journal.journal, prepared_pending)?.records
            }
        };
        drop(journal);
        let mut required_ids = Vec::new();
        let mut legacy_paths = BTreeSet::new();
        for (id, item) in evidence {
            if item.collect_required(records.get(&id).copied(), &mut legacy_paths) {
                required_ids.push(id.to_string());
            }
        }
        if required_ids.is_empty() {
            return Ok(());
        }
        let shown_ids = summarize_items(&required_ids, 3);
        let quoted_paths: Vec<String> = legacy_paths.iter().map(|path| repr_str(path)).collect();
        let shown_paths = summarize_items(&quoted_paths, 3);
        let (shown_ref, url) = (&self.ref_name, self.url_text());
        Err(Error::RemoteDamaged(format!(
            "refusing to publish {shown_ref} on {url} over {tip}: publishing only canonical \
             replica folders would remove legacy journal file(s) ({shown_paths}) affecting \
             replay of canonical events or their predecessors ({shown_ids}); retrying will not help. \
             Preserve {tip} and migrate or resolve those legacy dependencies before publishing \
             again"
        )))
    }

    fn scan_legacy<'a>(
        &mut self,
        tip: &str,
        legacy_files: &'a [LegacyBlob],
        wanted: &BTreeSet<EventId>,
        digester: &LegacyDigester,
        max_scan_bytes: usize,
    ) -> Result<BTreeMap<EventId, DepEvidence<'a>>, Error> {
        let mut evidence: BTreeMap<EventId, DepEvidence<'_>> = BTreeMap::new();
        let mut scanned: HashMap<(&str, JournalKind), ScannedBlob> = HashMap::new();
        let mut scanned_bytes = 0usize;
        for entry in legacy_files {
            if let Some(cached) = scanned.get_mut(&(entry.oid.as_str(), entry.kind)) {
                if let Some(ids) = cached.by_writer.remove(&entry.replica) {
                    for id in ids {
                        evidence
                            .entry(id)
                            .or_default()
                            .record_own(entry.kind, entry.path.as_str());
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
                JournalKind::Segment => digester.scan_segment(&bytes, wanted),
                JournalKind::Attempt => digester.scan_attempt(&bytes, wanted),
            };
            drop(bytes);
            let mut cached = ScannedBlob::default();
            for LegacyRecordMatch { id, kind } in matches {
                let dep = evidence.entry(id).or_default();
                match kind {
                    LegacyRecordKind::Unadmitted => {
                        dep.unadmitted_path.get_or_insert(entry.path.as_str());
                    }
                    LegacyRecordKind::Invalid { digest, .. } => {
                        dep.invalid_path.get_or_insert(entry.path.as_str());
                        dep.record_digest(digest, &entry.path);
                    }
                    LegacyRecordKind::Valid { writer, digest } => {
                        dep.record_digest(digest, &entry.path);
                        if writer == entry.replica {
                            dep.record_own(entry.kind, entry.path.as_str());
                        } else {
                            cached.by_writer.entry(writer).or_default().push(id);
                        }
                    }
                }
            }
            scanned.insert((entry.oid.as_str(), entry.kind), cached);
        }
        Ok(evidence)
    }

    fn legacy_scan_too_large(&self, tip: &str, max_scan_bytes: usize) -> Error {
        Error::GitError(format!(
            "refusing to publish {} on {} over {tip}: checking legacy journal files for \
             effects on canonical replay exceeds the legacy scan limit ({max_scan_bytes} \
             bytes); preserve {tip} and migrate or resolve those legacy dependencies before \
             publishing again",
            self.ref_name,
            self.url_text()
        ))
    }
}

pub(super) fn clean_replay_ids<'a>(
    projection: &'a Projection,
    pending: &[Value],
) -> Option<Cow<'a, BTreeSet<EventId>>> {
    if !projection.state().has_no_unresolved_deps() {
        return None;
    }
    let mut ids = Cow::Borrowed(projection.event_ids());
    for event in pending {
        let id = event.get("id")?.as_str().and_then(EventId::parse)?;
        let Value::Array(deps) = event.get("deps")? else {
            return None;
        };
        for dep in deps.iter() {
            if !ids.contains(&EventId::parse(dep.as_str()?)?) {
                return None;
            }
        }
        if !ids.to_mut().insert(id) {
            return None;
        }
    }
    Some(ids)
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
