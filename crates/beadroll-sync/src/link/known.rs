use std::collections::{BTreeMap, HashMap, HashSet};

use beadroll_core::id::is_replica_id;
use beadroll_core::published::{JournalKind, JournalPath};
use beadroll_git::{REGULAR_BLOB, TreeEntry, TreeListing};
use beadroll_store::layout;

#[derive(Debug)]
struct ListedEntry {
    oid: String,
    mode: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct LegacyBlob {
    pub path: String,
    pub replica: String,
    pub kind: JournalKind,
    pub oid: String,
}

pub(super) fn collect_legacy_blobs(files: &[TreeEntry]) -> Vec<LegacyBlob> {
    let mut legacy = Vec::new();
    for entry in files {
        if entry.is_blob()
            && let Ok(path) = std::str::from_utf8(&entry.path)
            && let Some(parsed) = JournalPath::legacy(path)
        {
            legacy.push(LegacyBlob {
                path: path.to_owned(),
                replica: parsed.replica.to_owned(),
                kind: parsed.kind,
                oid: entry.oid.clone(),
            });
        }
    }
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
        [events, replica] => *events == layout::EVENTS && is_replica_id(replica),
        [events, replica, claims] => {
            *events == layout::EVENTS && is_replica_id(replica) && *claims == layout::CLAIMS
        }
        _ => false,
    }
}

#[derive(Debug, Default)]
pub(super) struct KnownObjects {
    made: HashSet<String>,
    listed_tip: Option<String>,
    listed: HashMap<String, ListedEntry>,
    manifest: Option<ListedEntry>,
    non_canonical_listed: bool,
    legacy: Vec<LegacyBlob>,
    trees: HashMap<Vec<u8>, String>,
}

impl KnownObjects {
    pub(super) fn contains_blob(&self, path: &str, blob: &str) -> bool {
        self.made.contains(blob)
            || self
                .listed
                .get(path)
                .is_some_and(|listed| listed.oid == blob && listed.mode == REGULAR_BLOB)
    }

    pub(super) fn made_blob(&mut self, blob: String) {
        self.made.insert(blob);
    }

    pub(super) fn record_listing(&mut self, tip: &str, listing: TreeListing) -> Vec<TreeEntry> {
        self.before_merge();
        let missing_events = !listing.subtrees.contains_key(layout::EVENTS.as_bytes());
        let collides_with_journal_file = listing.subtrees.keys().any(|path| {
            std::str::from_utf8(path)
                .is_ok_and(|path| path == "manifest.json" || JournalPath::canonical(path).is_some())
        });
        let mut non_canonical =
            listing.non_canonical || missing_events || collides_with_journal_file;
        let mut legacy = Vec::new();
        for entry in &listing.files {
            let Ok(path) = std::str::from_utf8(&entry.path) else {
                continue;
            };
            if path == "manifest.json" {
                let listed = ListedEntry {
                    oid: entry.oid.clone(),
                    mode: entry.mode,
                };
                if self.manifest.replace(listed).is_some() {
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
                Some(JournalPath::Legacy(parsed)) if entry.is_blob() => {
                    legacy.push(LegacyBlob {
                        path: path.to_owned(),
                        replica: parsed.replica.to_owned(),
                        kind: parsed.kind,
                        oid: entry.oid.clone(),
                    });
                }
                _ => {}
            }
        }
        sort_legacy_blobs(&mut legacy);
        self.legacy = legacy;
        self.trees = listing.subtrees;
        self.non_canonical_listed = non_canonical;
        self.listed_tip = Some(tip.to_owned());
        listing.files
    }

    pub(super) fn listed_tip(&self) -> Option<&str> {
        self.listed_tip.as_deref()
    }

    pub(super) fn legacy_blobs(&self) -> &[LegacyBlob] {
        &self.legacy
    }

    pub(super) fn matches_listed(
        &self,
        tip: &str,
        manifest_sha: &str,
        blobs: &BTreeMap<String, String>,
    ) -> bool {
        self.manifest
            .as_ref()
            .is_some_and(|manifest| manifest.oid == manifest_sha && manifest.mode == REGULAR_BLOB)
            && !self.non_canonical_listed
            && self.listed_tip.as_deref() == Some(tip)
            && self.listed.len() == blobs.len()
            && blobs.iter().all(|(path, sha)| {
                self.listed
                    .get(path)
                    .is_some_and(|listed| listed.oid == *sha && listed.mode == REGULAR_BLOB)
            })
    }

    pub(super) fn tree(&self, path: &[u8]) -> Option<&String> {
        self.trees.get(path)
    }

    pub(super) fn before_merge(&mut self) {
        self.listed_tip = None;
        self.listed.clear();
        self.manifest = None;
        self.non_canonical_listed = false;
        self.legacy.clear();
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
