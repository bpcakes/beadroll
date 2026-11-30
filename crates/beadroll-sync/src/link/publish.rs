//! Publishes a manifest and journal tree in a commit parented by the fetched head. Git's ref
//! status determines the push outcome.

use std::collections::BTreeMap;
use std::ffi::OsStr;

use beadroll_core::event::FORMAT;
use beadroll_core::json::{self, Format, Object, Value};
use beadroll_git::{Ended, KillScope, PushOutcome, blob_tree_id, push_outcome};
use beadroll_store::{
    Fired, attempt_path, encode_events, hex_token, layout, relative, repair_tail, segment_files,
};

use super::Link;
use super::helpers::TreeBatch;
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

/// Filenames and blob names in a directory, in filename order.
type BlobEntries<'a> = Vec<(&'a str, &'a str)>;

impl Link<'_> {
    /// The tree to publish: the manifest and every journal file, with `pending`'s attempt at the
    /// place it will live if accepted. An interrupted write is never published. Its trees are made
    /// by one `mktree --batch`: the one the last fetch started, or one started now, ready when the
    /// blobs are.
    fn tree(&mut self, pending: &[Value]) -> Result<String, Error> {
        let mut trees = self.helpers.trees(&self.env);
        for path in segment_files(self.ws)? {
            repair_tail(self.ws, &path)?;
        }
        let (blobs, remembered) = self.blobs(pending)?;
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
                let (blobs, _) = self.blobs(pending)?;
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
            format!("040000 tree {events}\tevents\n100644 blob {manifest_sha}\tmanifest.json\n");
        self.make_tree(&mut trees, top)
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
                entries.push_str(&format!("040000 tree {tree}\tclaims\n"));
            }
            let tree = self.make_tree(trees, entries)?;
            rows.push_str(&format!("040000 tree {tree}\t{replica}\n"));
        }
        self.make_tree(trees, rows)
    }

    /// A conditional update: the new commit's parent is the head fetched, and the push is a plain
    /// fast-forward, so the remote refuses it if anyone else got there first. With `fence`, a
    /// commit is pushed even when nothing changed, so that any earlier in-flight update on the same
    /// head dies. [`Link::last_error`] keeps what git said when it did not go through.
    ///
    /// Failpoints: `publish.before` and `publish.result` (`error(CODE)` fails the publish) at its
    /// start; `push.before`, `push.reply` (`fail-reply` turns an accepted push into a lost
    /// acknowledgement) and `push.after-ok` around the push.
    pub fn publish(
        &mut self,
        tip: Option<&str>,
        note: &str,
        pending: &[Value],
        fence: PublishMode,
    ) -> Result<PushOutcome, Error> {
        let failpoints = std::sync::Arc::clone(&self.ws.settings.failpoints);
        failpoints.hit("publish.before");
        if let Some(Fired::Error(code)) = failpoints.hit("publish.result") {
            return Err(Error::injected(code, "publish.result"));
        }
        let tree = self.tree(pending)?;
        if let Some(tip) = tip
            && fence == PublishMode::IfChanged
            && self.tip_tree(tip)? == tree
        {
            self.last_commit = Some(tip.to_owned());
            return Ok(PushOutcome::Ok);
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
                self.last_error = error.to_string();
                return Ok(PushOutcome::Uncertain);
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
        let (outcome, said) = judged;
        if outcome == PushOutcome::Ok {
            // the remote holds it, whatever went wrong afterwards
            self.keep_published(&commit)?;
            self.last_commit = Some(commit);
            failpoints.hit("push.after-ok");
            return Ok(PushOutcome::Ok);
        }
        self.last_error = said;
        Ok(outcome)
    }
}

/// The canonical mktree input for ordinary files, allocated only for trees being written.
fn blob_entries(entries: &[(&str, &str)]) -> String {
    entries
        .iter()
        .map(|(name, oid)| format!("100644 blob {oid}\t{name}\n"))
        .collect()
}
