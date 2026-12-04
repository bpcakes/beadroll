//! The check made before anything is pushed onto a head: every journal file the head holds must
//! be in the tree to publish, whole. Journal files are those a merge brings in, numbered segments
//! and attempts named by their id, under names in UTF-8: what the whole team reads, and what
//! `bead sync` puts back if the store lost it. A file under any other name, which no merge brings
//! in and no other machine reads, holds up no publish, as it never did. Each blob read is checked
//! against its name.

use std::collections::BTreeMap;

use beadroll_git::Object as GitObject;
use beadroll_store::{Workspace, complete_prefix, layout};

use crate::error::Error;
use crate::link::Link;
use crate::link::merge::{attempt_shaped, segment_shaped};

impl Link<'_> {
    /// The first journal file at `commit`, the merged head, that the tree to publish (`blobs`, by
    /// path in the store) would not hold whole: an attempt file that is not there as published,
    /// or a segment whose complete records the outgoing one does not begin with. `None` when every
    /// one is there, which a merge of `commit` leaves, a segment with no complete record (never
    /// written to the store) left aside. The head's files are those its merge listed, every entry
    /// of a name listed twice included, when that was this link's last merge, else listed now;
    /// only what differs is read.
    pub(super) fn unmerged_journal(
        &mut self,
        commit: &str,
        blobs: &BTreeMap<String, String>,
    ) -> Result<Option<String>, Error> {
        let kept = self.known.listing(commit);
        let differing = match kept.map(|listing| differing(listing, blobs)) {
            Some(differing) => differing,
            None => {
                let listing = self.listing(commit)?;
                let named = listing.iter().filter_map(|(name, oid)| {
                    // a name that is not UTF-8 is no bead's, and no merge brings it in
                    Some((std::str::from_utf8(name).ok()?, oid.as_str()))
                });
                differing(named, blobs)
            }
        };
        for (path, theirs) in differing {
            let kept = if attempt_shaped(&path) {
                false // immutable: any other content is not it
            } else {
                let published = complete_prefix(&self.verified_blob(commit, &theirs)?);
                match blobs.get(&path) {
                    Some(ours) => self.outgoing_blob(commit, ours)?.starts_with(&published),
                    None => published.is_empty(),
                }
            };
            if !kept {
                return Ok(Some(path));
            }
        }
        Ok(None)
    }

    /// The content of blob `oid`, read for the preflight of a publish onto `commit`, checked
    /// against its name: a loose object can hold another blob's well-formed content, which git
    /// reads back without a word, and a shorter one there would make records the remote holds
    /// look kept. Content that does not hash to its name is `SYNC_REPO_DAMAGED`.
    fn verified_blob(&mut self, commit: &str, oid: &str) -> Result<Vec<u8>, Error> {
        let object = GitObject {
            oid: oid.to_owned(),
            kind: "blob".to_owned(),
            data: self.blob(commit, oid)?,
        };
        if object.matches_name() {
            return Ok(object.data);
        }
        Err(self.damage(&format!(
            "the content read for blob {oid} does not hash to that name"
        )))
    }

    /// A blob of the tree to publish, `oid`, read as [`Link::verified_blob`] reads it. A failed
    /// read is diagnosed against `commit`, which does not reach the blobs made for that tree: a
    /// blob `sync.git` lacks, as a prune racing the publish leaves, or holds as an object of
    /// another type, is `SYNC_REPO_DAMAGED` too, since bead made it as a blob. The head's own
    /// entries keep their diagnosis: a gitlink names a commit no fetch brings.
    fn outgoing_blob(&mut self, commit: &str, oid: &str) -> Result<Vec<u8>, Error> {
        match self.verified_blob(commit, oid) {
            Err(error)
                if !matches!(error, Error::SyncRepoDamaged(_)) && self.lacks_blob(oid)? =>
            {
                Err(self.damage(&format!(
                    "blob {oid}, of the tree to publish, is missing or not a blob"
                )))
            }
            read => read,
        }
    }
}

/// The journal files of `listing` (names with their objects, a name listed twice once for each)
/// that `blobs` does not hold as they are, in name order.
fn differing<'a>(
    listing: impl Iterator<Item = (&'a str, &'a str)>,
    blobs: &BTreeMap<String, String>,
) -> Vec<(String, String)> {
    let mut differing: Vec<(String, String)> = listing
        .filter(|(path, theirs)| {
            blobs.get(*path).map(String::as_str) != Some(*theirs)
                && (attempt_shaped(path) || segment_shaped(path))
        })
        .map(|(path, theirs)| (path.to_owned(), theirs.to_owned()))
        .collect();
    differing.sort();
    differing
}

/// What a publish held back for records it would drop ([`super::PublishOutcome::Unmerged`], the
/// remote's journal commit `commit` holding them at `path`) ends a sync or coordinated command
/// with: `IO`, naming the file. The merge made under the same lock should have brought them in, so
/// another round of the same command would only say the same.
pub(crate) fn unmerged(ws: &Workspace, path: &str, commit: &str) -> Error {
    // The command shown names no folder: the remote names its machines, and a name of its making
    // is never one to paste into a shell. The whole of `events/` holds a twin in another case too.
    beadroll_store::Error::io_message(format!(
        "nothing was published: {path} on the remote (journal commit {commit}) holds records that \
         this store ({}) lacks after merging it, and publishing would drop them from the remote. \
         If a file of the store changed during the command, `bead sync` puts back the records it \
         lost; if one of this machine's own segments was rewritten rather than cut short, that \
         sync stops with JOURNAL_FORK instead. If sync says this again, the store cannot hold the file as \
         published, and no sync will change that: \
         the remote's tree lists the name twice, with different contents, or the name differs \
         only in case from another's, on a filesystem that does not tell them apart. Compare the \
         entries `git ls-tree -r {commit} -- events/` lists in {}",
        ws.dir.display(),
        ws.dir.join(layout::SYNC_GIT).display(),
    ))
    .into()
}
