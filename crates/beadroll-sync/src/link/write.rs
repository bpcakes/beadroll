//! Writes to sync.git through persistent git processes: hash-object between fetches for files the
//! memo cannot validate, mktree per publication and update-ref transactions after fetches and
//! pushes. Unusable answers fall back to standalone commands.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use beadroll_git::{NoAnswer, path_line};
use beadroll_store::{FileKey, Memo, REMOTE_REF, claim_files, claim_keys, segment_files};

use super::Link;
use super::helpers::TreeBatch;
use crate::error::Error;

/// What local journal blob names are needed for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BlobUse {
    /// To compare with a tree: any blob the memo remembers will do.
    Comparison,
    /// To build the tree pushed: only blobs the sync repository holds are taken from the memo.
    Publication,
}

impl Link<'_> {
    /// Local journal blobs by store path, under the lock. Reuse a memoized hash while the file
    /// identity matches: an attempt file's is the one taken in this locked phase, each stat-ed
    /// once whoever asks ([`claim_keys`]). A publication tree additionally requires the blob to
    /// exist in sync.git: this link created it or the last merged tree references it at this
    /// path, protecting against garbage collection. Merge comparisons need only the hash. Hash and
    /// remember other files; failures may indicate local damage.
    pub(super) fn local_blobs(
        &mut self,
        for_tree: BlobUse,
    ) -> Result<BTreeMap<String, String>, Error> {
        let ws = self.ws;
        let segments = segment_files(ws)?;
        let attempts = claim_files(ws)?;
        let keys = (segments.iter().map(|file| FileKey::of(file)))
            .chain(claim_keys(ws, &attempts).iter().copied())
            .collect::<Vec<_>>();
        let files: Vec<&PathBuf> = segments.iter().chain(attempts.iter()).collect();
        let names = store_names(&ws.dir, &files)?;
        let present: BTreeSet<&str> = names.iter().map(String::as_str).collect();
        let memo = self.memo.get_or_insert_with(|| Memo::load(ws));
        memo.retain(|name| present.contains(name));
        let mut blobs = BTreeMap::new();
        let mut unknown = Vec::new();
        for ((file, name), key) in files.iter().zip(&names).zip(keys) {
            let remembered = key
                .as_ref()
                .and_then(|key| memo.blob(name, key))
                .filter(|blob| {
                    for_tree == BlobUse::Comparison || self.known.contains_blob(name, blob)
                });
            match remembered {
                Some(blob) => {
                    blobs.insert(name.clone(), blob.to_owned());
                }
                None => unknown.push((file.as_path(), name, key)),
            }
        }
        if unknown.is_empty() {
            return Ok(blobs);
        }
        let paths: Vec<&Path> = unknown.iter().map(|(file, ..)| *file).collect();
        let shas = self.hash_files(&paths)?;
        for ((_, name, key), sha) in unknown.into_iter().zip(shas) {
            self.hashed.push(name.clone());
            if let Some(key) = key {
                self.memo().hashed(name, key, &sha);
            }
            self.known.made_blob(sha.clone());
            blobs.insert(name.clone(), sha);
        }
        Ok(blobs)
    }

    /// Blobs for `paths`, in order, through persistent hash-object or standalone fallback. Both
    /// read the files' names one a line, each quoted where git would read another name from it
    /// ([`path_line`]). Failures may indicate local damage.
    fn hash_files(&mut self, paths: &[&Path]) -> Result<Vec<String>, Error> {
        match self.helpers.hash(&self.env, paths) {
            Ok(shas) => Ok(shas),
            Err(NoAnswer) => {
                let mut input = Vec::new();
                for path in paths {
                    // a name with a NUL, which no listed file has: git would hash another file
                    let line = path_line(path).ok_or_else(|| {
                        Error::Validation(format!("{} has a NUL in its name", path.display()))
                    })?;
                    input.extend(line);
                }
                let args = ["hash-object", "-w", "--no-filters", "--stdin-paths"].map(OsStr::new);
                let printed = self.git(&args, Some(input))?;
                let shas: Vec<String> = printed.split_whitespace().map(str::to_owned).collect();
                if shas.len() != paths.len() {
                    return Err(Error::GitError(format!(
                        "git hash-object named {} blobs for {} files",
                        shas.len(),
                        paths.len()
                    )));
                }
                Ok(shas)
            }
        }
    }

    /// Writes `data` as a blob using hash-object -w --stdin. Failure may indicate local damage.
    pub(super) fn blob_of(&mut self, data: Vec<u8>) -> Result<String, Error> {
        match self.helpers.hash_data(&self.env, &data) {
            Ok(sha) => Ok(sha),
            Err(NoAnswer) => {
                let args = ["hash-object", "-w", "--stdin"].map(OsStr::new);
                self.git(&args, Some(data))
            }
        }
    }

    /// Creates the tree from `entries` (`mktree -z` input) through this publish's mktree batch
    /// process while available, else a one-shot `mktree -z`. Failure may indicate local damage,
    /// among it an entry's object of another type ([`Link::mistyped`]).
    pub(super) fn make_tree(
        &self,
        trees: &mut TreeBatch,
        entries: String,
    ) -> Result<String, Error> {
        if let Ok(tree) = trees.make(entries.as_bytes()) {
            return Ok(tree);
        }
        let args = [OsStr::new("mktree"), "-z".as_ref()];
        match self.git(&args, Some(entries.as_bytes().to_vec())) {
            Err(error) if !matches!(error, Error::SyncRepoDamaged(_)) => {
                Err(self.mistyped(&entries).unwrap_or(error))
            }
            made => made,
        }
    }

    /// `SYNC_REPO_DAMAGED` for an entry of `entries` (`mktree -z` input) whose object `sync.git`
    /// holds as another type than the entry says: bead made each object an entry names as that
    /// type, and hashing it again never mends this, as git keeps whatever object is already under
    /// a name. Told by one `cat-file --batch-check` of the entries' objects, never by what mktree
    /// said, which quotes each entry's name. `None` when each is of its type or missing (a blob
    /// hashed again mends that), or the question goes unanswered.
    fn mistyped(&self, entries: &str) -> Option<Error> {
        let named: Vec<(&str, &str)> = entries
            .split('\0')
            .filter_map(|row| {
                let (meta, _) = row.split_once('\t')?;
                let mut fields = meta.split(' ').skip(1); // the mode
                Some((fields.next()?, fields.next()?))
            })
            .collect();
        let mut input = Vec::new();
        for (_, oid) in &named {
            input.extend_from_slice(oid.as_bytes());
            input.push(b'\n');
        }
        let args = ["cat-file", "--batch-check"].map(OsStr::new);
        let answer = match self.git(&args, Some(input)) {
            Ok(answer) => answer,
            Err(error @ Error::SyncRepoDamaged(_)) => return Some(error),
            Err(_) => return None,
        };
        let mut lines = answer.lines();
        for (kind, oid) in named {
            // `OID TYPE SIZE`, or `OID missing`
            let mut fields = lines.next()?.split(' ');
            if fields.next() != Some(oid) {
                return None;
            }
            match fields.next() {
                Some(found) if found != kind && found != "missing" => {
                    return Some(self.damage(&format!(
                        "object {oid}, made as a {kind} for a tree to publish, is a {found} there"
                    )));
                }
                _ => {}
            }
        }
        None
    }

    /// After fetching `tip` into `mine`, update refs/beads/remote to keep the fetched objects
    /// reachable and delete `mine` in the same transaction. Ignore failures of these bookkeeping
    /// calls, falling back to separate invocations if the transaction cannot answer.
    ///
    /// Deleting the fetch ref can race another fetch's check of all refs. That fetch retries
    /// (`fetch.retry`), including when this transaction removes the ref sooner than two calls did.
    pub(super) fn keep_fetched(&mut self, tip: &str, mine: &str) -> Result<(), Error> {
        if self
            .transaction(&[
                format!("update {REMOTE_REF} {tip}"),
                format!("delete {mine}"),
            ])
            .is_ok()
        {
            return Ok(());
        }
        self.run(&[OsStr::new("update-ref"), REMOTE_REF.as_ref(), tip.as_ref()])?;
        self.run(&[OsStr::new("update-ref"), "-d".as_ref(), mine.as_ref()])?;
        Ok(())
    }

    /// Starts the link's `update-ref` if the fetch did not, once a publish knows it will push:
    /// it is ready when the push is done.
    pub(super) fn ready_refs(&mut self) {
        self.helpers.ready_refs(&self.env);
    }

    /// Updates `refs/beads/remote` to the accepted commit as best-effort cache bookkeeping: the
    /// remote already holds `commit`, so lock contention (such as a concurrent unlocked fetch) or
    /// local cache failure must never turn an accepted push into an error.
    pub(super) fn keep_published(&mut self, commit: &str) {
        if self
            .transaction(&[format!("update {REMOTE_REF} {commit}")])
            .is_ok()
        {
            return;
        }
        let _ = self.run(&[
            OsStr::new("update-ref"),
            REMOTE_REF.as_ref(),
            commit.as_ref(),
        ]);
    }

    /// `commands` as one transaction of the link's `update-ref`, started when first needed;
    /// one that does not go through ends it.
    fn transaction(&mut self, commands: &[String]) -> Result<(), NoAnswer> {
        self.helpers.transaction(&self.env, commands)
    }
}

/// Each of `files` by its path in the store at `dir`, refused (`VALIDATION`) unless that path is
/// UTF-8. Bead writes no other name, and a merge brings none in. Read as text, a byte that is not
/// UTF-8 becomes U+FFFD: the file would be published under a name that is not its own, which
/// this store's next merge would look for in vain, and two such names could come to one entry and
/// lose a file. Only the path within the store counts, not how `dir` itself is spelled.
fn store_names(dir: &Path, files: &[&PathBuf]) -> Result<Vec<String>, Error> {
    files
        .iter()
        .map(|file| {
            let name = file.strip_prefix(dir).unwrap_or(file);
            let text = name.to_str().ok_or_else(|| {
                Error::Validation(format!(
                    "the journal file {name:?} in {} has a name that is not UTF-8, which bead \
                     never writes and cannot publish as it is: move it out of the store",
                    dir.display()
                ))
            })?;
            Ok(text.to_owned())
        })
        .collect()
}

#[cfg(test)]
mod tests;
