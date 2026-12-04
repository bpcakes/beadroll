//! Evidence that a memoized object is present in this repository. File identity is checked by
//! the memo separately; a remembered name alone does not prove that git still holds its bytes.
//! The last merge's listing of its head is kept, every entry of a name a tree lists twice
//! included, so that a publish onto that head checks its tree against it without walking the head
//! again.

use std::collections::{HashMap, HashSet};

#[derive(Debug, Default)]
pub(super) struct KnownObjects {
    made: HashSet<String>,
    /// The object listed last under each name.
    listed: HashMap<String, String>,
    /// The earlier entries of a name a tree lists twice, with their objects: a merge leaves the
    /// last one alone in the store.
    beside: Vec<(String, String)>,
    /// The commit whose listing `listed` and `beside` hold, once a merge went through all of it.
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
        if let Some(earlier) = self.listed.get(&path)
            && *earlier != blob
        {
            self.beside.push((path.clone(), earlier.clone()));
        }
        self.listed.insert(path, blob);
    }

    /// The merge went through every entry of `commit`'s listing.
    pub(super) fn listed_all(&mut self, commit: &str) {
        self.listing_of = Some(commit.to_owned());
    }

    /// Every nontree entry of `commit` named in UTF-8, by name, with its object, in no order (a
    /// name listed twice with another object each time once for each): what the last merge listed,
    /// when that was `commit` and the merge went through it all.
    pub(super) fn listing(&self, commit: &str) -> Option<impl Iterator<Item = (&str, &str)>> {
        (self.listing_of.as_deref() == Some(commit)).then(|| {
            let entries = self
                .listed
                .iter()
                .chain(self.beside.iter().map(|(n, o)| (n, o)));
            entries.map(|(name, object)| (name.as_str(), object.as_str()))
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
        self.beside.clear();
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
