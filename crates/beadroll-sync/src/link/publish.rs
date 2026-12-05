//! Publishes a manifest and journal tree in a commit parented by the merged head. Git's ref
//! status determines the push outcome.
//!
//! Before anything is pushed onto a head, the tree to publish is checked against that head's
//! ([`Link::unmerged_journal`]): every journal file there must be in the new tree, whole. A store
//! that lost records after its merge (a file truncated, removed or moved by hand), or that cannot
//! hold them as published, is answered with [`PublishOutcome::Unmerged`] and nothing is pushed.
//! Unlike a rejection, that is not retried: the merge just made should have brought the records
//! in, so the command ends with an error naming the file ([`unmerged`]).
//!
//! A publish that fails says where it stopped ([`PublishError`]): before its push started, when
//! nothing was sent, or at the push, when the remote may have taken it.

use std::collections::BTreeMap;
use std::ffi::OsStr;

use beadroll_core::event::FORMAT;
use beadroll_core::json::{self, Format, Object, Value};
use beadroll_git::{Ended, KillScope, PushOutcome, Stopped, blob_tree_id, push_outcome};
use beadroll_store::{
    Fired, WorkspaceLock, attempt_path, encode_events, hex_token, layout, relative, repair_tail,
    segment_files,
};

use super::helpers::TreeBatch;
use super::{Link, MergedTip};
use crate::error::Error;
use crate::link::write::BlobUse;

mod preflight;
pub(crate) use preflight::unmerged;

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
    /// store lost them since, or cannot hold them as published (a name the head's tree lists
    /// twice, or two that differ only in case on a filesystem that does not tell them apart):
    /// merging again may not help, and a
    /// caller ends with an error naming the file rather than retrying. Only journal files a merge
    /// brings in count: one under a name no merge takes is no other machine's to keep.
    Unmerged {
        /// The journal file, by its path in the published tree and the store.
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

/// A [`Link::publish`] that failed, by where it stopped.
pub(crate) enum PublishError {
    /// Before git started its push (its output files or its process could not be made among
    /// them): nothing was sent.
    Unsent(Error),
    /// Once git started its push, or what `publish.result` injects in place of one: the remote
    /// may have taken it.
    Pushing(Error),
}

impl From<PublishError> for Error {
    fn from(error: PublishError) -> Error {
        match error {
            PublishError::Unsent(error) | PublishError::Pushing(error) => error,
        }
    }
}

/// A publish made ready to push, or what it came to with nothing to push.
enum Ready {
    /// The commit to push, and what the remote's ref named when the head it is a child of was
    /// fetched (`None`: no ref), which the push leases.
    Push {
        commit: String,
        over: Option<String>,
    },
    Done(PublishOutcome),
}

/// Filenames and blob names in a directory, in filename order.
type BlobEntries<'a> = Vec<(&'a str, &'a str)>;

/// Where a published tree holds its manifest.
const MANIFEST: &str = "manifest.json";

/// A tree to publish, made by [`Link::tree`].
struct Outgoing {
    /// The tree's name.
    tree: String,
    /// The blob of every journal file in it, by its path in the store.
    blobs: BTreeMap<String, String>,
    /// The manifest's blob.
    manifest: String,
}

impl Link<'_> {
    /// The tree to publish: the manifest and every journal file, with `pending`'s attempt at the
    /// place it will live if accepted. An interrupted write is never published. Its trees are made
    /// by one `mktree --batch`: the one the last fetch started, or one started now, ready when the
    /// blobs are. With it, the blob of every journal file in it, by its path in the store, and the
    /// manifest's.
    fn tree(&mut self, pending: &[Value]) -> Result<Outgoing, Error> {
        let mut trees = self.helpers.trees(&self.env);
        for path in segment_files(self.ws)? {
            repair_tail(self.ws, &path)?;
        }
        let (mut blobs, remembered) = self.blobs(pending)?;
        let reused = self.reused_trees.len();
        let events = match self.events_tree(&mut trees, &blobs) {
            // A remembered blob or reused tree `sync.git` no longer holds. Every file is hashed
            // again and every tree rebuilt, as before the caches. A reused tree can be lost even
            // when this publication freshly hashed all its blobs. An object `sync.git` holds as
            // another type than its entry says is damage (make_tree tells it), which hashing again
            // never mends: git keeps whatever object is already under the name.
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
        let manifest = self.blob_of(manifest.into_bytes())?;
        let top = format!("040000 tree {events}\tevents\0100644 blob {manifest}\t{MANIFEST}\0");
        let tree = self.make_tree(&mut trees, top)?;
        Ok(Outgoing {
            tree,
            blobs,
            manifest,
        })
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
            // `events/` is reported, never left out of the tree without a word. A NUL would end
            // its `mktree -z` entry early and start another: no file has one, but a pending
            // attempt's place is made from its events.
            let group = match parts.as_slice() {
                _ if path.contains('\0') => {
                    return Err(Error::Validation(format!(
                        "{} is not a journal segment or an attempt bead publishes: a name holds a \
                         NUL",
                        path.escape_debug()
                    )));
                }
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
    /// the push is a fast-forward that lands only while the remote's ref names that head as its
    /// fetch read it, so the remote refuses it if anyone else got there first, or rewound the ref
    /// since.
    /// With `fence`, a commit is pushed even when nothing changed, so that any earlier in-flight
    /// update on the same head dies. Under the store lock; a head another link merged, or this one
    /// before a rebuild, is `IO`. Nothing is pushed that would drop records `parent` holds, a
    /// journal file of it missing from the new tree or cut short there: that is
    /// [`PublishOutcome::Unmerged`], which no retry answers, where a head that moved, either way,
    /// is [`PublishOutcome::Rejected`], to fetch and merge again. A blob that check reads which does
    /// not hash to its name, or is missing, is `SYNC_REPO_DAMAGED`, as is any blob the push would
    /// send (every blob of the tree at a path `parent` does not hold, or of a first publication)
    /// that `sync.git` lacks or holds as another type.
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
        Ok(self.publish_staged(lock, parent, note, pending, fence)?)
    }

    /// [`Link::publish`], a failure told by where it stopped: a command's attempt that was never
    /// sent is the command's to drop, one whose push may have landed is not.
    pub(crate) fn publish_staged(
        &mut self,
        lock: &WorkspaceLock<'_>,
        parent: &MergedTip,
        note: &str,
        pending: &[Value],
        fence: PublishMode,
    ) -> Result<PublishOutcome, PublishError> {
        let unsent = PublishError::Unsent;
        self.require_workspace_lock(lock).map_err(unsent)?;
        parent.require_link(self).map_err(unsent)?;
        let failpoints = std::sync::Arc::clone(&self.ws.settings.failpoints);
        failpoints.hit("publish.before");
        if let Some(Fired::Error(code)) = failpoints.hit("publish.result") {
            return Err(PublishError::Pushing(Error::injected(
                code,
                "publish.result",
            )));
        }
        match self.ready(parent, note, pending, fence).map_err(unsent)? {
            Ready::Push { commit, over } => self.push(commit, over.as_deref()),
            Ready::Done(outcome) => Ok(outcome),
        }
    }

    /// The commit to push onto `parent`, made once its tree passes the check against `parent`'s,
    /// or what the publish came to with nothing to push.
    fn ready(
        &mut self,
        parent: &MergedTip,
        note: &str,
        pending: &[Value],
        fence: PublishMode,
    ) -> Result<Ready, Error> {
        let Outgoing {
            tree,
            blobs,
            manifest,
        } = self.tree(pending)?;
        self.ws.settings.failpoints.hit("publish.preflight");
        let tip = parent.tip().map(|tip| tip.commit_oid());
        if let Some(head) = parent.tip() {
            let commit = head.commit_oid();
            if self.tip_tree(commit)? == tree {
                if fence == PublishMode::IfChanged {
                    return Ok(Ready::Done(PublishOutcome::Unchanged {
                        tip: head.ref_oid().to_owned(),
                        commit: commit.to_owned(),
                    }));
                }
            } else if let Some(path) = self.unmerged_journal(commit, &blobs, &manifest)? {
                return Ok(Ready::Done(PublishOutcome::Unmerged {
                    path,
                    commit: commit.to_owned(),
                }));
            }
        } else {
            // a first publication: the push sends every blob, the manifest's too
            let sent = blobs.values().chain([&manifest]).map(String::as_str);
            self.outgoing_present(sent)?;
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
        Ok(Ready::Push {
            commit: self.git(&args, None)?,
            over: parent.tip().map(|head| head.ref_oid().to_owned()),
        })
    }

    /// Pushes `commit` to the coordination ref as a fast-forward of `over`, what the ref named when
    /// the head merged was fetched (`None`: no ref), and says what came of it. A failure before git
    /// started is [`PublishError::Unsent`].
    ///
    /// The push lands only while the ref still names `over`, under an explicit lease. A remote
    /// rewound since, to an ancestor of that head, would otherwise take the commit as a fast-forward
    /// of what it names now, and git would send what that ancestor lacks: blobs the preflight let
    /// pass because the merged head holds them, which `sync.git` may no longer have. The lease
    /// makes that push [`PublishOutcome::Rejected`] instead, as one onto a head moved on is.
    fn push(&mut self, commit: String, over: Option<&str>) -> Result<PublishOutcome, PublishError> {
        let failpoints = std::sync::Arc::clone(&self.ws.settings.failpoints);
        let refspec = format!("{commit}:{}", self.ref_name);
        // what the ref must name for the push to land (empty: no ref), as the fetch read it, an
        // annotated tag's own object included; a lease that holds forces nothing, as `commit` is a
        // child of that head, and one that fails is git's `[rejected] (stale info)`
        let lease = format!(
            "--force-with-lease={}:{}",
            self.ref_name,
            over.unwrap_or_default()
        );
        // through the link's remote, as `git push NAME` pushes (its own push URL as it is);
        // --no-verify: the user's client pre-push hooks are written for their code pushes; the
        // remote's own hooks still apply. `--`: a repository-controlled remote string is never a
        // git option.
        failpoints.hit("push.before");
        let pushed = self
            .remote_env()
            .map_err(PublishError::Unsent)?
            .git([
                OsStr::new("push"),
                "--porcelain".as_ref(),
                "--no-verify".as_ref(),
                lease.as_ref(),
                "--".as_ref(),
                self.remote_name.as_ref(),
                refspec.as_ref(),
            ])
            .timeout(self.ws.settings.net_timeout)
            .reap(KillScope::Client)
            .launch();
        let mut push = match pushed {
            Ok(push) => push,
            Err(stopped) => return unanswered(stopped),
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
}

/// What a push that gave no output came to: one git never started sent nothing (`Unsent`); one
/// that ran out of time may have landed, as one the remote never answered may (`Uncertain`); any
/// other failure once git started may have landed too, and keeps its error (`Pushing`), so the
/// attempt it carried is never dropped as unsent.
fn unanswered(stopped: Stopped) -> Result<PublishOutcome, PublishError> {
    match stopped {
        Stopped::Unstarted(error) => Err(PublishError::Unsent(error.into())),
        Stopped::Started(error @ beadroll_git::Error::Timeout { .. }) => {
            Ok(PublishOutcome::Uncertain {
                detail: error.to_string(),
            })
        }
        Stopped::Started(error) => Err(PublishError::Pushing(error.into())),
    }
}

/// The `mktree -z` input for ordinary files, allocated only for trees being written.
fn blob_entries(entries: &[(&str, &str)]) -> String {
    entries
        .iter()
        .map(|(name, oid)| format!("100644 blob {oid}\t{name}\0"))
        .collect()
}

#[cfg(test)]
mod tests;
