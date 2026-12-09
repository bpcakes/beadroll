use std::collections::{BTreeMap, BTreeSet, HashSet};

use beadroll_core::id::EventId;
use beadroll_core::journal::Journal;
use beadroll_core::json::Value;
use beadroll_core::published::JournalKind;
use beadroll_core::state::State;
use beadroll_core::text::repr_str;
use beadroll_store::load_journal_strict_into;

use super::PreparedPending;
use crate::error::Error;
use crate::link::Link;
use crate::link::known::{LegacyBlob, collect_legacy_blobs};
use crate::tx::{Deferred, HeldJournal};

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
        let legacy_journal = canonical.journal.sibling_empty();
        drop(canonical);
        if unresolved.is_empty() {
            return Ok(());
        }
        let (required_ids, legacy_paths) = self.find_legacy_predecessors(
            tip,
            &legacy_files,
            &unresolved,
            &canonical_unplaced,
            HeldJournal::new(legacy_journal, deferred),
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
        mut legacy: HeldJournal<'_>,
    ) -> Result<(Vec<String>, BTreeSet<String>), Error> {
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
                            if unresolved.contains(&id) {
                                unadmitted_legacy
                                    .entry(id)
                                    .or_default()
                                    .insert(entry.path.clone());
                            }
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
            if let Some(canonical_digest) = canonical_unplaced.get(dep)
                && let Some(event) = settled.unplaced_event(*dep)
                && event.content_digest() != *canonical_digest
            {
                found = true;
                legacy_paths.insert(event.origin().to_owned());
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
