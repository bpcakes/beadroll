use std::collections::{BTreeMap, HashMap, HashSet};

use beadroll_git::REGULAR_BLOB;

#[derive(Debug)]
struct ListedEntry {
    oid: String,
    mode: u32,
}

#[derive(Debug, Default)]
pub(super) struct KnownObjects {
    made: HashSet<String>,
    listed_tip: Option<String>,
    listed: HashMap<String, ListedEntry>,
    manifest: Option<ListedEntry>,
    non_canonical_listed: bool,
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

    pub(super) fn listed_manifest(&mut self, oid: String, mode: u32) {
        if self.manifest.replace(ListedEntry { oid, mode }).is_some() {
            self.non_canonical_listed = true;
        }
    }

    pub(super) fn listed_blob(&mut self, path: String, oid: String, mode: u32) {
        if self
            .listed
            .insert(path, ListedEntry { oid, mode })
            .is_some()
        {
            self.non_canonical_listed = true;
        }
    }

    pub(super) fn mark_non_canonical(&mut self) {
        self.non_canonical_listed = true;
    }

    pub(super) fn finish_listing(&mut self, tip: &str) {
        self.listed_tip = Some(tip.to_owned());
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

    pub(super) fn listed_trees(&mut self, trees: HashMap<Vec<u8>, String>) {
        self.trees = trees;
    }

    pub(super) fn tree(&self, path: &[u8]) -> Option<&String> {
        self.trees.get(path)
    }

    pub(super) fn before_merge(&mut self) {
        self.listed_tip = None;
        self.listed.clear();
        self.manifest = None;
        self.non_canonical_listed = false;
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
