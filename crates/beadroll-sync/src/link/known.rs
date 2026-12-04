//! Evidence that a memoized object is present in this repository. File identity is checked by
//! the memo separately; a remembered name alone does not prove that git still holds its bytes.
//! The last merge's listing of its head is kept whole, names that are not UTF-8 included, so that
//! a publish onto that head checks its tree against it without walking the head again.

use std::collections::{HashMap, HashSet};

#[derive(Debug, Default)]
pub(super) struct KnownObjects {
    made: HashSet<String>,
    listed: HashMap<String, String>,
    /// The listed names that are not UTF-8, which no store holds, with their objects.
    unstored: Vec<(Vec<u8>, String)>,
    /// The commit whose whole listing `listed` and `unstored` hold, once a merge went through it.
    listing_of: Option<String>,
    trees: HashMap<Vec<u8>, String>,
}

impl KnownObjects {
    pub(super) fn contains_blob(&self, path: &str, blob: &str) -> bool {
        self.made.contains(blob) || self.listed.get(path).is_some_and(|listed| listed == blob)
    }

    pub(super) fn made_blob(&mut self, blob: String) {
        self.made.insert(blob);
    }

    pub(super) fn listed_blob(&mut self, path: String, blob: String) {
        self.listed.insert(path, blob);
    }

    pub(super) fn listed_unstored(&mut self, name: Vec<u8>, object: String) {
        self.unstored.push((name, object));
    }

    /// The merge went through every entry of `commit`'s listing.
    pub(super) fn listed_all(&mut self, commit: &str) {
        self.listing_of = Some(commit.to_owned());
    }

    /// Every nontree entry of `commit`, by name, with its object, in no order: what the last merge
    /// listed, when that was `commit` and the merge went through it all.
    pub(super) fn listing(&self, commit: &str) -> Option<impl Iterator<Item = (&[u8], &str)>> {
        (self.listing_of.as_deref() == Some(commit)).then(|| {
            let stored = self.listed.iter();
            let stored = stored.map(|(path, object)| (path.as_bytes(), object.as_str()));
            let unstored = self.unstored.iter();
            stored.chain(unstored.map(|(name, object)| (name.as_slice(), object.as_str())))
        })
    }

    pub(super) fn listed_trees(&mut self, trees: HashMap<Vec<u8>, String>) {
        self.trees = trees;
    }

    pub(super) fn tree(&self, path: &[u8]) -> Option<&String> {
        self.trees.get(path)
    }

    /// Each merge supplies its own reachability evidence, even when it merges no head.
    pub(super) fn before_merge(&mut self) {
        self.listed.clear();
        self.unstored.clear();
        self.listing_of = None;
        self.forget_trees();
    }

    /// A repack may prune objects made here unless a published tree reaches them. Rehashing also
    /// discards this evidence before making the blobs again.
    pub(super) fn forget_made(&mut self) {
        self.made.clear();
    }

    pub(super) fn forget_trees(&mut self) {
        self.trees.clear();
    }

    /// No evidence from the repository being set aside applies to its replacement.
    pub(super) fn before_replacement(&mut self) {
        self.forget_made();
        self.before_merge();
    }
}
