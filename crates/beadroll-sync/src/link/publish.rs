//! Publishes a manifest and journal tree in a commit parented by the merged head. Git's ref
//! status determines the push outcome.
//!
//! Before anything is pushed onto a head, the tree to publish is checked against that head's
//! ([`Link::unmerged_journal`]): every journal file there must be in the new tree, whole. A store
//! that lost records after its merge (a file truncated, removed or moved by hand), or that cannot
//! hold them as published, is answered with [`PublishOutcome::Unmerged`] and nothing is pushed.
//! Unlike a rejection, that is not retried: the merge just made should have brought the records
//! in, so the command ends with an error naming the file ([`unmerged`]).

use std::collections::BTreeMap;
use std::ffi::OsStr;

use beadroll_core::event::FORMAT;
use beadroll_core::json::{self, Format, Object, Value};
use beadroll_git::{
    Ended, KillScope, Object as GitObject, PushOutcome, blob_tree_id, c_quoted, push_outcome,
};
use beadroll_store::{
    Fired, Workspace, WorkspaceLock, attempt_path, complete_prefix, encode_events, hex_token,
    layout, relative, repair_tail, segment_files,
};

use super::helpers::TreeBatch;
use super::merge::{attempt_shaped, segment_shaped};
use super::{Link, MergedTip};
use crate::error::Error;
use crate::link::write::BlobUse;

/// Whether publication skips an unchanged tree or fences earlier pushes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PublishMode {
    /// Nothing is pushed when the tree is the remote tip's already.
    IfChanged,
    /// A commit is pushed even onto the same tree, fencing off earlier pushes still in flight.
    Fence,
}

/// What [`Link::publish`] came to. What git said of a push that did not go through comes with it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PublishOutcome {
    /// The remote took the push: its ref names this commit.
    Ok {
        /// The commit published.
        commit: String,
    },
    /// The tree was the merged head's already, and nothing was pushed.
    Unchanged {
        /// What the remote's ref names, an annotated tag itself where it is one.
        tip: String,
        /// The journal commit there, whose tree it is.
        commit: String,
    },
    /// The remote refuses the update (a hook, permissions, a rule on the ref): retrying will not
    /// help.
    Refused {
        /// What git said of the refusal.
        detail: String,
    },
    /// The head moved, or the remote could not take the push: fetch and merge again.
    Rejected {
        /// What git said of the rejection.
        detail: String,
    },
    /// Nothing was pushed: the tree to publish would have dropped records that the merged head
    /// holds at `path` and the store's copy does not. The merge brings those in, so this says the
    /// store lost them since, or cannot hold them as published (two paths that differ only in
    /// case, on a filesystem that does not tell them apart, or a name that is not UTF-8): merging
    /// again may not help, and a caller ends with an error naming the file rather than retrying.
    Unmerged {
        /// The journal file, by its path in the published tree and the store; a name that is not
        /// UTF-8, which no store holds, quoted as git quotes it ([`c_quoted`]).
        path: String,
        /// The merged head's journal commit.
        commit: String,
    },
    /// The push timed out or its answer was lost: the remote may have taken it.
    Uncertain {
        /// What git said, or the timeout.
        detail: String,
    },
}

impl PublishOutcome {
    /// Which of git's push outcomes this is, without its commit or what git said. A push held
    /// back for records it would drop ([`PublishOutcome::Unmerged`]) counts as a refusal: nothing
    /// landed, and another round of the same command would not get further.
    pub fn kind(&self) -> PushOutcome {
        match self {
            Self::Ok { .. } | Self::Unchanged { .. } => PushOutcome::Ok,
            Self::Refused { .. } | Self::Unmerged { .. } => PushOutcome::Refused,
            Self::Rejected { .. } => PushOutcome::Rejected,
            Self::Uncertain { .. } => PushOutcome::Uncertain,
        }
    }

    /// What the remote's ref names once the publish went through: the commit pushed, or the head
    /// left as it was.
    pub fn tip(&self) -> Option<&str> {
        match self {
            Self::Ok { commit } => Some(commit),
            Self::Unchanged { tip, .. } => Some(tip),
            Self::Refused { .. }
            | Self::Rejected { .. }
            | Self::Unmerged { .. }
            | Self::Uncertain { .. } => None,
        }
    }

    /// What git said of a push that did not go through: nothing for one never made.
    pub fn detail(&self) -> Option<&str> {
        match self {
            Self::Ok { .. } | Self::Unchanged { .. } | Self::Unmerged { .. } => None,
            Self::Refused { detail } | Self::Rejected { detail } | Self::Uncertain { detail } => {
                Some(detail)
            }
        }
    }
}

/// Filenames and blob names in a directory, in filename order.
type BlobEntries<'a> = Vec<(&'a str, &'a str)>;

impl Link<'_> {
    /// The tree to publish: the manifest and every journal file, with `pending`'s attempt at the
    /// place it will live if accepted. An interrupted write is never published. Its trees are made
    /// by one `mktree --batch`: the one the last fetch started, or one started now, ready when the
    /// blobs are. With it, the blob of every journal file in it, by its path in the store.
    fn tree(&mut self, pending: &[Value]) -> Result<(String, BTreeMap<String, String>), Error> {
        let mut trees = self.helpers.trees(&self.env);
        for path in segment_files(self.ws)? {
            repair_tail(self.ws, &path)?;
        }
        let (mut blobs, remembered) = self.blobs(pending)?;
        let reused = self.reused_trees.len();
        let events = match self.events_tree(&mut trees, &blobs) {
            // A remembered blob or reused tree `sync.git` no longer holds. Every file is hashed
            // again and every tree rebuilt, as before the caches. A reused tree can be lost even
            // when this publication freshly hashed all its blobs.
            Err(error)
                if (remembered || self.reused_trees.len() > reused)
                    && !matches!(error, Error::SyncRepoDamaged(_)) =>
            {
                self.forget_blobs();
                self.known.forget_trees();
                (blobs, _) = self.blobs(pending)?;
                trees.retry(&self.env);
                self.events_tree(&mut trees, &blobs)?
            }
            built => built?,
        };
        let mut manifest = Object::new();
        manifest.insert("format".into(), Value::from(FORMAT));
        manifest.insert("workspace".into(), Value::from(self.ws.id.as_str()));
        let mut manifest = json::write(&Value::from(manifest), Format::SORTED_ASCII)?;
        manifest.push('\n');
        let manifest_sha = self.blob_of(manifest.into_bytes())?;
        let top =
            format!("040000 tree {events}\tevents\0100644 blob {manifest_sha}\tmanifest.json\0");
        Ok((self.make_tree(&mut trees, top)?, blobs))
    }

    /// Every journal file's blob, by its path in the store, with `pending`'s attempt at the place
    /// it will live if accepted; and whether any was remembered rather than hashed now.
    fn blobs(&mut self, pending: &[Value]) -> Result<(BTreeMap<String, String>, bool), Error> {
        let hashed = self.hashed.len();
        let mut blobs = self.local_blobs(BlobUse::Publication)?;
        self.save_memo();
        let remembered = self.hashed.len() - hashed < blobs.len();
        if !pending.is_empty() {
            let place = relative(self.ws, &attempt_path(self.ws, pending));
            blobs.insert(place, self.blob_of(encode_events(pending)?)?);
        }
        Ok((blobs, remembered))
    }

    /// The tree of `events/` that `blobs` make, by path in the store.
    fn events_tree(
        &mut self,
        trees: &mut TreeBatch,
        blobs: &BTreeMap<String, String>,
    ) -> Result<String, Error> {
        let mut folders: BTreeMap<&str, BTreeMap<&str, BlobEntries<'_>>> = BTreeMap::new();
        for (path, sha) in blobs {
            let parts: Vec<&str> = path.split('/').collect();
            // a machine's segments, and its accepted attempts under `claims/`: anything else under
            // `events/` is reported, never left out of the tree without a word
            let group = match parts.as_slice() {
                [_, _, _] => "",
                [_, _, group, _] if *group == layout::CLAIMS => group,
                _ => {
                    return Err(Error::Validation(format!(
                        "{path} is not a journal segment or an attempt bead publishes"
                    )));
                }
            };
            folders
                .entry(parts.get(1).copied().unwrap_or_default())
                .or_default()
                .entry(group)
                .or_default()
                .push((parts.last().copied().unwrap_or_default(), sha));
        }
        let mut rows = String::new();
        for (replica, groups) in &folders {
            let mut entries = blob_entries(groups.get("").map_or(&[], Vec::as_slice));
            if let Some(claims) = groups.get(layout::CLAIMS) {
                let path = format!("events/{replica}/claims");
                let known = self
                    .known
                    .tree(path.as_bytes())
                    .filter(|oid| blob_tree_id(claims, oid.len()).as_ref() == Some(oid));
                let tree = if let Some(oid) = known {
                    self.reused_trees.push(path);
                    oid.clone()
                } else {
                    self.make_tree(trees, blob_entries(claims))?
                };
                entries.push_str(&format!("040000 tree {tree}\tclaims\0"));
            }
            let tree = self.make_tree(trees, entries)?;
            rows.push_str(&format!("040000 tree {tree}\t{replica}\0"));
        }
        self.make_tree(trees, rows)
    }

    /// A conditional update: the new commit's parent is the head this link merged, `parent`, and
    /// the push is a plain fast-forward, so the remote refuses it if anyone else got there first.
    /// With `fence`, a commit is pushed even when nothing changed, so that any earlier in-flight
    /// update on the same head dies. Under the store lock; a head another link merged, or this one
    /// before a rebuild, is `IO`. Nothing is pushed that would drop records `parent` holds, a
    /// journal file of it missing from the new tree or cut short there: that is
    /// [`PublishOutcome::Unmerged`], which no retry answers, where a head that moved is
    /// [`PublishOutcome::Rejected`], to fetch and merge again. A blob that check reads which does
    /// not hash to its name, or is missing, is `SYNC_REPO_DAMAGED`.
    ///
    /// Failpoints: `publish.before` and `publish.result` (`error(CODE)` fails the publish) at its
    /// start; `publish.preflight` once the tree is made, before that check; `push.before`,
    /// `push.reply` (`fail-reply` turns an accepted push into a lost acknowledgement) and
    /// `push.after-ok` around the push.
    ///
    /// A head that was only fetched is not one to publish onto:
    ///
    /// ```compile_fail
    /// fn publish_unmerged(
    ///     link: &mut beadroll_sync::Link<'_>,
    ///     lock: &beadroll_store::WorkspaceLock<'_>,
    ///     fetched: &beadroll_sync::FetchedHead,
    /// ) {
    ///     let _ = link.publish(lock, fetched, "sync", &[], beadroll_sync::PublishMode::IfChanged);
    /// }
    /// ```
    pub fn publish(
        &mut self,
        lock: &WorkspaceLock<'_>,
        parent: &MergedTip,
        note: &str,
        pending: &[Value],
        fence: PublishMode,
    ) -> Result<PublishOutcome, Error> {
        self.require_workspace_lock(lock)?;
        parent.require_link(self)?;
        let failpoints = std::sync::Arc::clone(&self.ws.settings.failpoints);
        failpoints.hit("publish.before");
        if let Some(Fired::Error(code)) = failpoints.hit("publish.result") {
            return Err(Error::injected(code, "publish.result"));
        }
        let (tree, blobs) = self.tree(pending)?;
        failpoints.hit("publish.preflight");
        let tip = parent.tip().map(|tip| tip.commit_oid());
        if let Some(head) = parent.tip() {
            let commit = head.commit_oid();
            if self.tip_tree(commit)? == tree {
                if fence == PublishMode::IfChanged {
                    return Ok(PublishOutcome::Unchanged {
                        tip: head.ref_oid().to_owned(),
                        commit: commit.to_owned(),
                    });
                }
            } else if let Some(path) = self.unmerged_journal(commit, &blobs)? {
                return Ok(PublishOutcome::Unmerged {
                    path,
                    commit: commit.to_owned(),
                });
            }
        }
        // there is a push to make: the `update-ref` for the ref after it starts while the commit is
        // made, and is ready when the push is done
        self.ready_refs();
        let subject = format!("bead {note} {}", hex_token(12));
        let mut args: Vec<&OsStr> = vec![OsStr::new("commit-tree"), OsStr::new(&tree)];
        if let Some(tip) = tip {
            args.extend([OsStr::new("-p"), OsStr::new(tip)]);
        }
        args.extend([OsStr::new("-m"), OsStr::new(&subject)]);
        let commit = self.git(&args, None)?;
        let refspec = format!("{commit}:{}", self.ref_name);
        // through the link's remote, as `git push NAME` pushes (its own push URL as it is);
        // --no-verify: the user's client pre-push hooks are written for their code pushes; the
        // remote's own hooks still apply. `--`: a repository-controlled remote string is never a
        // git option.
        failpoints.hit("push.before");
        let pushed = self
            .remote_env()?
            .git([
                OsStr::new("push"),
                "--porcelain".as_ref(),
                "--no-verify".as_ref(),
                "--".as_ref(),
                self.remote_name.as_ref(),
                refspec.as_ref(),
            ])
            .timeout(self.ws.settings.net_timeout)
            .reap(KillScope::Client)
            .run();
        let mut push = match pushed {
            Ok(push) => push,
            Err(error @ beadroll_git::Error::Timeout { .. }) => {
                return Ok(PublishOutcome::Uncertain {
                    detail: error.to_string(),
                });
            }
            Err(error) => return Err(error.into()),
        };
        let mut judged = push_outcome(push.ended, &push.stdout, &push.stderr, &refspec);
        if failpoints.hit("push.reply") == Some(Fired::FailReply) && judged.0 == PushOutcome::Ok {
            // the remote took it, whatever the exit status said; the answer never arrived, git's
            // status line with it
            push.ended = Ended::Exit(1);
            push.stdout.clear();
            push.stderr = b"connection closed after remote accepted".to_vec();
            judged = push_outcome(push.ended, &push.stdout, &push.stderr, &refspec);
        }
        let (outcome, detail) = judged;
        Ok(match outcome {
            PushOutcome::Ok => {
                // the remote holds it, whatever went wrong afterwards
                self.keep_published(&commit);
                failpoints.hit("push.after-ok");
                PublishOutcome::Ok { commit }
            }
            PushOutcome::Refused => PublishOutcome::Refused { detail },
            PushOutcome::Rejected => PublishOutcome::Rejected { detail },
            PushOutcome::Uncertain => PublishOutcome::Uncertain { detail },
        })
    }

    /// The first journal file at `commit`, the merged head, that the tree to publish (`blobs`, by
    /// path in the store) would not hold whole: an attempt file that is not there as published,
    /// or a segment whose complete records the outgoing one does not begin with. A name that is
    /// not UTF-8 is in no store, so in no tree to publish: one shaped as a journal file is named
    /// quoted ([`c_quoted`]). `None` when every one is there, which a merge of `commit` leaves, a
    /// segment with no complete record (never written to the store) left aside. The head's files
    /// are those its merge listed, when that was this link's last merge, else listed now; only
    /// what differs is read.
    fn unmerged_journal(
        &mut self,
        commit: &str,
        blobs: &BTreeMap<String, String>,
    ) -> Result<Option<String>, Error> {
        let kept = self.known.listing(commit);
        let differing = match kept.map(|listing| differing(listing, blobs)) {
            Some(differing) => differing,
            None => {
                let listing = self.listing(commit)?;
                let listing = listing.iter();
                differing(
                    listing.map(|(name, oid)| (name.as_slice(), oid.as_str())),
                    blobs,
                )
            }
        };
        for (name, theirs) in differing {
            let ours = std::str::from_utf8(&name)
                .ok()
                .and_then(|path| blobs.get(path));
            let kept = if attempt_shaped(&String::from_utf8_lossy(&name)) {
                false // immutable: any other content is not it
            } else {
                let published = complete_prefix(&self.verified_blob(commit, &theirs)?);
                match ours {
                    Some(ours) => self.outgoing_blob(commit, ours)?.starts_with(&published),
                    None => published.is_empty(),
                }
            };
            if !kept {
                let path = String::from_utf8(name)
                    .unwrap_or_else(|unstored| c_quoted(unstored.as_bytes()));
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
    /// read is diagnosed against `commit`, which does not reach the blobs made for that tree: one
    /// `sync.git` lacks, as a prune racing the publish leaves, is `SYNC_REPO_DAMAGED` too. The
    /// head's own entries keep their diagnosis: a gitlink names a commit no fetch brings.
    fn outgoing_blob(&mut self, commit: &str, oid: &str) -> Result<Vec<u8>, Error> {
        match self.verified_blob(commit, oid) {
            Err(error) if !matches!(error, Error::SyncRepoDamaged(_)) && self.lacks(oid)? => {
                Err(self.damage(&format!("blob {oid}, of the tree to publish, is missing")))
            }
            read => read,
        }
    }
}

/// The journal files of `listing` (names with their objects) that `blobs` does not hold as they
/// are, in name order.
fn differing<'a>(
    listing: impl Iterator<Item = (&'a [u8], &'a str)>,
    blobs: &BTreeMap<String, String>,
) -> Vec<(Vec<u8>, String)> {
    let mut differing: Vec<(Vec<u8>, String)> = listing
        .filter(|(name, theirs)| {
            let ours = std::str::from_utf8(name)
                .ok()
                .and_then(|path| blobs.get(path));
            // an invalid byte reads as U+FFFD, never a `/`: the shape of the name as it is
            let shape = String::from_utf8_lossy(name);
            ours.map(String::as_str) != Some(*theirs)
                && (attempt_shaped(&shape) || segment_shaped(&shape))
        })
        .map(|(name, theirs)| (name.to_vec(), theirs.to_owned()))
        .collect();
    differing.sort();
    differing
}

/// What a publish held back for records it would drop ([`PublishOutcome::Unmerged`], the remote's
/// journal commit `commit` holding them at `path`) ends a sync or coordinated command with: `IO`,
/// naming the file. The merge made under the same lock should have brought them in, so another
/// round of the same command would only say the same.
pub(crate) fn unmerged(ws: &Workspace, path: &str, commit: &str) -> Error {
    beadroll_store::Error::io_message(format!(
        "nothing was published: {path} on the remote (journal commit {commit}) holds records that \
         this store ({}) lacks after merging it, and publishing would drop them from the remote. \
         Either a file of the store changed during the command, or the store cannot hold that \
         file as published: its name differs only in case from another's, on a filesystem that \
         does not tell them apart, or is not UTF-8 (quoted, as git quotes it). Run `bead sync`, \
         and if it says this again, compare the two",
        ws.dir.display()
    ))
    .into()
}

/// The `mktree -z` input for ordinary files, allocated only for trees being written.
fn blob_entries(entries: &[(&str, &str)]) -> String {
    entries
        .iter()
        .map(|(name, oid)| format!("100644 blob {oid}\t{name}\0"))
        .collect()
}
