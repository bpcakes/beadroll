//! The check made before anything is pushed onto a head: every journal file the head holds must
//! be in the tree to publish, whole. Journal files are those a merge brings in, numbered segments
//! and attempts named by their id, under names in UTF-8: what the whole team reads, and what
//! `bead sync` puts back if the store lost it. A file under any other name, which no merge brings
//! in and no other machine reads, holds up no publish, as it never did. Each blob read is checked
//! against its name, and every other blob the push may send, one the head does not list as that
//! blob at that path (the manifest's included), is checked to be in `sync.git`. The same object
//! elsewhere in the head is no evidence, as git's sparse walk of it passes over a directory left
//! as it was, nor is a gitlink, which every walk of it passes over.
//!
//! The presence check is for a blob `sync.git` lost before the command, to damage or to a program
//! outside bead: it ends the command in `SYNC_REPO_DAMAGED`, which making `sync.git` again
//! repairs. Nothing of bead's removes a blob while the command runs: objects leave `sync.git` only
//! under the store lock, which a publish holds through its push ([`Link::maintain`],
//! [`Link::rebuild`]), and a fetch outside it only adds them (it makes `sync.git` again only when
//! that was made in another object format, which the fetch of the head published onto settled
//! first). A blob the check passes over, the head's own or one a program outside bead removes
//! meanwhile, fails the push if git needs it, and leaves the remote as it was: git moves the
//! remote's ref only once the remote holds every object the new head reaches. The command then
//! ends in that failure rather than making `sync.git` again, and the next one checks again.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;

use beadroll_git::{FileKind, NoAnswer, Object as GitObject};
use beadroll_store::{Workspace, complete_prefix, layout};

use super::MANIFEST;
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
    /// only what differs is read. Then each blob of `blobs` and the manifest's, `manifest`, that
    /// the head does not list as that blob at that path, which the push may send, must be in
    /// `sync.git` ([`Link::outgoing_present`]), unless it was read whole here.
    pub(super) fn unmerged_journal(
        &mut self,
        commit: &str,
        blobs: &BTreeMap<String, String>,
        manifest: &str,
    ) -> Result<Option<String>, Error> {
        let kept = self.known.listing(commit);
        let surveyed = kept.map(|listing| survey(listing, blobs, manifest));
        let Survey {
            differing,
            mut fresh,
        } = match surveyed {
            Some(survey) => survey,
            None => {
                // its files alone: the trees the last merge vouched for stay as they are
                let listing = self.listing(commit)?.files;
                let named = listing.iter().filter_map(|file| {
                    // a name that is not UTF-8 is no bead's, and no merge brings it in
                    let name = std::str::from_utf8(&file.path).ok()?;
                    Some((name, file.oid.as_str(), file.kind))
                });
                survey(named, blobs, manifest)
            }
        };
        for (path, theirs) in differing {
            let kept = if attempt_shaped(&path) {
                false // immutable: any other content is not it
            } else {
                let published = complete_prefix(&self.verified_blob(commit, &theirs)?);
                match blobs.get(&path) {
                    Some(ours) => {
                        // read whole and hashed: there as a blob
                        fresh.remove(ours);
                        self.outgoing_blob(commit, ours)?.starts_with(&published)
                    }
                    None => published.is_empty(),
                }
            };
            if !kept {
                return Ok(Some(path));
            }
        }
        self.outgoing_present(fresh.iter().map(String::as_str))?;
        Ok(None)
    }

    /// Checks that each blob of `oids`, which a push would send, is in `sync.git` as a blob, without
    /// reading any: asked of the link's persistent reader, and what no persistent git answers of a
    /// standalone `cat-file --batch-check`, so that a command starts no git for it. One missing, or
    /// of another type, as damage or a program outside bead leaves between commands, would only
    /// fail the push; here it is `SYNC_REPO_DAMAGED`, which the command recovers from by making
    /// `sync.git` again.
    pub(super) fn outgoing_present<'a>(
        &mut self,
        oids: impl Iterator<Item = &'a str>,
    ) -> Result<(), Error> {
        let oids: Vec<&str> = oids.collect::<BTreeSet<_>>().into_iter().collect();
        let mut found = 0;
        for &oid in &oids {
            match self.helpers.objects.kind(oid) {
                Ok(Some(kind)) if kind == "blob" => found += 1,
                Ok(_) => return Err(self.lost_outgoing(oid)),
                Err(NoAnswer) => break, // the rest, standalone
            }
        }
        let rest = &oids[found..];
        if rest.is_empty() {
            return Ok(());
        }
        let mut input = Vec::new();
        for oid in rest {
            input.extend_from_slice(oid.as_bytes());
            input.push(b'\n');
        }
        let args = ["cat-file", "--batch-check"].map(OsStr::new);
        let answer = self.git(&args, Some(input))?;
        let mut lines = answer.lines();
        for &oid in rest {
            // `OID blob SIZE`, or `OID missing`
            let line = lines.next().unwrap_or_default();
            let mut fields = line.split(' ');
            if fields.next() != Some(oid) || fields.next() != Some("blob") {
                return Err(self.lost_outgoing(oid));
            }
        }
        Ok(())
    }

    fn lost_outgoing(&self, oid: &str) -> Error {
        self.damage(&format!(
            "blob {oid}, of the tree to publish, is missing or not a blob"
        ))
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
    /// blob `sync.git` lacks, or holds as an object of another type, is `SYNC_REPO_DAMAGED` too,
    /// since bead made it as a blob. The head's own entries keep their diagnosis: a gitlink names
    /// a commit no fetch brings.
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

/// What a head's listing says of the tree to publish.
struct Survey {
    /// The journal files of the listing that the tree does not hold as they are, in name order,
    /// with the head's objects: a name listed twice once for each.
    differing: Vec<(String, String)>,
    /// The tree's blobs, the manifest's included, at paths where the listing does not hold them as
    /// those blobs, which a push may send: at a new path, or a changed one, whatever it is named.
    fresh: BTreeSet<String>,
}

/// [`Survey`] of `blobs` and the manifest's blob, `manifest`, against `listing`, a head's names
/// with their objects and what each is.
fn survey<'a>(
    listing: impl Iterator<Item = (&'a str, &'a str, FileKind)>,
    blobs: &BTreeMap<String, String>,
    manifest: &str,
) -> Survey {
    // the entries a push leaves out whatever else it walks: git marks every blob of a directory
    // the head and the tree both hold, changed or not, but none of a directory left as it was
    let mut held = BTreeSet::new();
    let mut differing = Vec::new();
    for (path, theirs, kind) in listing {
        if kind == FileKind::Blob {
            held.insert((path, theirs));
        }
        if blobs.get(path).map(String::as_str) != Some(theirs)
            && (attempt_shaped(path) || segment_shaped(path))
        {
            differing.push((path.to_owned(), theirs.to_owned()));
        }
    }
    differing.sort();
    let fresh = blobs
        .iter()
        .map(|(path, oid)| (path.as_str(), oid.as_str()))
        .chain([(MANIFEST, manifest)])
        .filter(|entry| !held.contains(entry))
        .map(|(_, oid)| oid.to_owned())
        .collect();
    Survey { differing, fresh }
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
         sync stops with JOURNAL_FORK instead. If sync says this again, first make sure nothing \
         outside bead writes to the store's files, which would cut it short again. If nothing \
         does, the store cannot hold the file as published: the remote's tree lists the name \
         twice, with different contents, or the name differs only in case from another's, on a \
         filesystem that does not tell them apart. Compare the entries \
         `git ls-tree -r {commit} -- events/` lists in {}",
        ws.dir.display(),
        ws.dir.join(layout::SYNC_GIT).display(),
    ))
    .into()
}
