use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use beadroll_core::id::ReplicaId;
use beadroll_core::journal::JournalOrder;
use beadroll_core::published::{JournalEntryPath, JournalPath, MANIFEST};
use beadroll_git::{Oid, REGULAR_BLOB, RootEntry, TreeEntry, TreeListing};
use beadroll_store::layout;

use super::JournalFormat;

#[derive(Debug)]
struct ListedEntry {
    oid: Oid,
    mode: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct LegacyBlob {
    pub path: String,
    pub replica: String,
    pub kind: JournalOrder,
    pub oid: Oid,
}

impl LegacyBlob {
    fn new(path: &str, parsed: JournalEntryPath<'_, &str>, oid: &Oid) -> Self {
        Self {
            path: path.to_owned(),
            replica: parsed.replica.to_owned(),
            kind: parsed.kind,
            oid: oid.to_owned(),
        }
    }
}

pub(super) fn collect_legacy_blobs(files: &[TreeEntry]) -> Vec<LegacyBlob> {
    let mut legacy: Vec<_> = files
        .iter()
        .filter_map(|entry| {
            let path = std::str::from_utf8(&entry.path).ok()?;
            let parsed = JournalPath::legacy(path)?;
            Some(LegacyBlob::new(path, parsed, &entry.oid))
        })
        .collect();
    sort_legacy_blobs(&mut legacy);
    legacy
}

fn sort_legacy_blobs(legacy: &mut [LegacyBlob]) {
    legacy.sort_by(|a, b| (a.kind, &a.path, &a.oid).cmp(&(b.kind, &b.path, &b.oid)));
}

fn is_reserved_journal_dir(path: &str) -> bool {
    let parts: Vec<&str> = path.split('/').collect();
    match parts.as_slice() {
        [events] => *events == layout::EVENTS,
        [events, replica] => *events == layout::EVENTS && ReplicaId::parse(replica).is_some(),
        [events, replica, claims] => {
            *events == layout::EVENTS
                && ReplicaId::parse(replica).is_some()
                && *claims == layout::CLAIMS
        }
        _ => false,
    }
}

#[derive(Debug, Default)]
pub(super) struct KnownObjects {
    made: HashSet<Oid>,
    listed_tip: Option<Oid>,
    listed: HashMap<String, ListedEntry>,
    manifest: Option<ListedEntry>,
    non_canonical_listed: bool,
    legacy: Vec<LegacyBlob>,
    trees: BTreeMap<Vec<u8>, Oid>,
    board_extras: Vec<RootEntry>,
    board_manifest_count: usize,
    board_events_count: usize,
    board_reserved_invalid: bool,
    board_events_invalid: bool,
}

impl KnownObjects {
    pub(super) fn contains_blob(&self, path: &str, blob: &Oid) -> bool {
        self.made.contains(blob)
            || self
                .listed
                .get(path)
                .is_some_and(|listed| &listed.oid == blob && listed.mode == REGULAR_BLOB)
    }

    pub(super) fn made_blob(&mut self, blob: Oid) {
        self.made.insert(blob);
    }

    pub(super) fn record_listing_for(
        &mut self,
        tip: &Oid,
        listing: TreeListing,
        format: JournalFormat,
    ) -> Vec<TreeEntry> {
        self.before_merge();
        let missing_events = !listing.subtrees.contains_key(layout::EVENTS.as_bytes());
        let collides_with_journal_file = listing.subtrees.keys().any(|path| {
            std::str::from_utf8(path)
                .is_ok_and(|path| path == MANIFEST || JournalPath::canonical(path).is_some())
        });
        let board_extra_events_subtree = format == JournalFormat::Board
            && listing.subtrees.keys().any(|path| {
                let Some(rest) = path.strip_prefix(b"events/") else {
                    return false;
                };
                std::str::from_utf8(rest)
                    .ok()
                    .and_then(ReplicaId::parse)
                    .is_none()
            });
        let board_duplicate_events_subtree = format == JournalFormat::Board
            && listing
                .duplicate_subtrees
                .iter()
                .any(|path| path == b"events" || path.starts_with(b"events/"));
        let board_non_canonical_events_subtree = format == JournalFormat::Board
            && listing
                .non_canonical_subtrees
                .iter()
                .any(|path| path == b"events" || path.starts_with(b"events/"));
        if format == JournalFormat::Board
            && (board_extra_events_subtree
                || board_duplicate_events_subtree
                || board_non_canonical_events_subtree
                || collides_with_journal_file)
        {
            self.board_events_invalid = true;
        }
        let mut non_canonical = listing.non_canonical
            || missing_events
            || collides_with_journal_file
            || board_extra_events_subtree
            || board_duplicate_events_subtree
            || board_non_canonical_events_subtree;
        for entry in &listing.files {
            let Ok(path) = std::str::from_utf8(&entry.path) else {
                if format == JournalFormat::Board
                    && (entry.path == b"events" || entry.path.starts_with(b"events/"))
                {
                    self.board_events_invalid = true;
                    non_canonical = true;
                }
                continue;
            };
            if path == MANIFEST {
                let listed = ListedEntry {
                    oid: entry.oid.clone(),
                    mode: entry.mode,
                };
                if self.manifest.replace(listed).is_some() {
                    non_canonical = true;
                }
                continue;
            }
            if format == JournalFormat::Board {
                if self.record_board_events_entry(path, entry) {
                    non_canonical = true;
                }
                continue;
            }
            if is_reserved_journal_dir(path) {
                non_canonical = true;
                continue;
            }
            match JournalPath::parse(path) {
                Some(JournalPath::Canonical(_)) => {
                    let listed = ListedEntry {
                        oid: entry.oid.clone(),
                        mode: entry.mode,
                    };
                    if self.listed.insert(path.to_owned(), listed).is_some() {
                        non_canonical = true;
                    }
                }
                Some(JournalPath::Legacy(parsed)) => {
                    self.legacy.push(LegacyBlob::new(path, parsed, &entry.oid))
                }
                None => {}
            }
        }
        if format == JournalFormat::Board && self.record_board_root_entries(listing.root_entries) {
            non_canonical = true;
        }
        sort_legacy_blobs(&mut self.legacy);
        self.trees = listing.subtrees;
        self.non_canonical_listed = non_canonical;
        self.listed_tip = Some(tip.to_owned());
        listing.files
    }

    fn record_board_events_entry(&mut self, path: &str, entry: &TreeEntry) -> bool {
        if path != layout::EVENTS && !path.starts_with("events/") {
            return false;
        }
        match JournalPath::parse(path) {
            Some(JournalPath::Canonical(parsed)) if parsed.kind == JournalOrder::Sequenced => {
                if !matches!(entry.mode, REGULAR_BLOB | 0o100755) {
                    self.board_events_invalid = true;
                }
                let listed = ListedEntry {
                    oid: entry.oid.clone(),
                    mode: entry.mode,
                };
                if self.listed.insert(path.to_owned(), listed).is_some() {
                    self.board_events_invalid = true;
                    return true;
                }
                false
            }
            _ => {
                self.board_events_invalid = true;
                true
            }
        }
    }

    fn record_board_root_entries(&mut self, root_entries: Vec<RootEntry>) -> bool {
        let mut non_canonical = false;
        let mut seen_extra = HashSet::new();
        for entry in root_entries {
            if entry.name == MANIFEST.as_bytes() {
                self.board_manifest_count += 1;
                if !matches!(entry.mode, REGULAR_BLOB | 0o100755) {
                    self.board_reserved_invalid = true;
                }
                continue;
            }
            if entry.name == layout::EVENTS.as_bytes() {
                self.board_events_count += 1;
                if entry.mode != 0o040000 {
                    self.board_reserved_invalid = true;
                }
                continue;
            }
            if !seen_extra.insert(entry.name.clone()) {
                non_canonical = true;
            }
            self.board_extras.push(entry);
        }
        non_canonical
    }

    pub(super) fn manifest_oid(&self) -> Option<&Oid> {
        self.manifest.as_ref().map(|entry| &entry.oid)
    }

    pub(super) fn board_root_structure_ok(&self) -> bool {
        self.board_manifest_count == 1
            && self.board_events_count <= 1
            && !self.board_reserved_invalid
            && !self.board_events_invalid
    }

    pub(super) fn board_extras(&self) -> &[RootEntry] {
        &self.board_extras
    }

    pub(super) fn board_replica_dirs(&self) -> BTreeSet<ReplicaId> {
        let mut replicas = BTreeSet::new();
        for path in self.listed.keys() {
            if let Some(parsed) = JournalPath::canonical(path)
                && parsed.kind == JournalOrder::Sequenced
            {
                replicas.insert(parsed.replica);
            }
        }
        for path in self.trees.keys() {
            if let Some(rest) = path.strip_prefix(b"events/")
                && let Ok(name) = std::str::from_utf8(rest)
                && let Some(id) = ReplicaId::parse(name)
            {
                replicas.insert(id);
            }
        }
        replicas
    }

    pub(super) fn matches_listed_for_board(
        &self,
        tip: &Oid,
        manifest_sha: &Oid,
        blobs: &BTreeMap<String, Oid>,
        extras: &[RootEntry],
    ) -> bool {
        self.matches_listed(tip, manifest_sha, blobs) && self.board_extras == extras
    }

    pub(super) fn listed_tip(&self) -> Option<&Oid> {
        self.listed_tip.as_ref()
    }

    pub(super) fn legacy_blobs(&self) -> &[LegacyBlob] {
        &self.legacy
    }

    pub(super) fn matches_listed(
        &self,
        tip: &Oid,
        manifest_sha: &Oid,
        blobs: &BTreeMap<String, Oid>,
    ) -> bool {
        self.manifest
            .as_ref()
            .is_some_and(|manifest| &manifest.oid == manifest_sha && manifest.mode == REGULAR_BLOB)
            && !self.non_canonical_listed
            && self.listed_tip.as_ref() == Some(tip)
            && self.listed.len() == blobs.len()
            && blobs.iter().all(|(path, sha)| {
                self.listed
                    .get(path)
                    .is_some_and(|listed| listed.oid == *sha && listed.mode == REGULAR_BLOB)
            })
    }

    pub(super) fn tree(&self, path: &[u8]) -> Option<&Oid> {
        self.trees.get(path)
    }

    pub(super) fn before_merge(&mut self) {
        self.listed_tip = None;
        self.listed.clear();
        self.manifest = None;
        self.non_canonical_listed = false;
        self.legacy.clear();
        self.board_extras.clear();
        self.board_manifest_count = 0;
        self.board_events_count = 0;
        self.board_reserved_invalid = false;
        self.board_events_invalid = false;
        self.forget_trees();
    }

    pub(super) fn forget_made(&mut self) {
        self.made.clear();
    }

    pub(super) fn forget_trees(&mut self) {
        self.trees.clear();
    }

    pub(super) fn before_replacement(&mut self) {
        self.forget_made();
        self.before_merge();
    }
}
