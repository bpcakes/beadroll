use std::collections::BTreeMap;
use std::ffi::OsStr;

use beadroll_core::event::FORMAT;
use beadroll_core::json::{self, Fields, Format, Value};
use beadroll_git::{Ended, KillScope, PushOutcome, blob_tree_id, push_outcome};
use beadroll_store::{
    Fired, encode_events, hex_token, layout, relative, repair_tail, segment_files,
    validated_attempt_path,
};

use super::helpers::TreeBatch;
use super::{Link, segment_shaped};
use crate::error::Error;
use crate::link::write::BlobUse;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PublishMode {
    IfChanged,
    Fence,
}

type BlobEntries<'a> = Vec<(&'a str, &'a str)>;

struct BuiltTree {
    tree: String,
    manifest: String,
    blobs: BTreeMap<String, String>,
}

impl Link<'_> {
    fn tree(&mut self, pending: &[Value]) -> Result<BuiltTree, Error> {
        let mut trees = self.helpers.trees(&self.env);
        for path in segment_files(self.ws)? {
            if segment_shaped(&relative(self.ws, &path)) {
                repair_tail(self.ws, &path)?;
            }
        }
        let (mut blobs, remembered) = self.blobs(pending)?;
        let reused = self.reused_trees.len();
        let events = match self.events_tree(&mut trees, &blobs) {
            Err(error)
                if (remembered || self.reused_trees.len() > reused)
                    && !matches!(error, Error::SyncRepoDamaged(_)) =>
            {
                self.forget_blobs();
                self.known.forget_trees();
                let (refreshed, _) = self.blobs(pending)?;
                blobs = refreshed;
                trees.retry(&self.env);
                self.events_tree(&mut trees, &blobs)?
            }
            built => built?,
        };
        let manifest = Fields::new()
            .with("format", FORMAT)
            .with("workspace", self.ws.id.as_str())
            .into_value();
        let mut manifest = json::write(&manifest, Format::SORTED_ASCII)?;
        manifest.push('\n');
        let manifest_sha = self.blob_of(manifest.into_bytes())?;
        let top =
            format!("040000 tree {events}\tevents\n100644 blob {manifest_sha}\tmanifest.json\n");
        let tree = self.make_tree(&mut trees, top)?;
        Ok(BuiltTree {
            tree,
            manifest: manifest_sha,
            blobs,
        })
    }

    fn blobs(&mut self, pending: &[Value]) -> Result<(BTreeMap<String, String>, bool), Error> {
        let hashed = self.hashed.len();
        let mut blobs = self.local_blobs(BlobUse::Publication)?;
        self.save_memo();
        let remembered = self.hashed.len() - hashed < blobs.len();
        if !pending.is_empty() {
            let target = validated_attempt_path(self.ws, pending)?;
            let place = relative(self.ws, &target);
            let blob = self.blob_of(encode_events(pending)?)?;
            if blobs.get(&place).is_some_and(|existing| existing != &blob) {
                return Err(Error::Validation(format!(
                    "{place} already exists as an accepted attempt with different contents"
                )));
            }
            blobs.insert(place, blob);
        }
        Ok((blobs, remembered))
    }

    fn events_tree(
        &mut self,
        trees: &mut TreeBatch,
        blobs: &BTreeMap<String, String>,
    ) -> Result<String, Error> {
        let mut folders: BTreeMap<&str, BTreeMap<&str, BlobEntries<'_>>> = BTreeMap::new();
        for (path, sha) in blobs {
            let parts: Vec<&str> = path.split('/').collect();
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
        let BuiltTree {
            tree,
            manifest,
            blobs,
        } = self.tree(pending)?;
        if let Some(tip) = tip
            && fence == PublishMode::IfChanged
            && (self.tip_tree(tip)? == tree || self.known.matches_listed(tip, &manifest, &blobs))
        {
            self.last_commit = Some(tip.to_owned());
            return Ok(PushOutcome::Ok);
        }
        self.ready_refs();
        let subject = format!("bead {note} {}", hex_token(12));
        let mut args: Vec<&OsStr> = vec![OsStr::new("commit-tree"), OsStr::new(&tree)];
        if let Some(tip) = tip {
            args.extend([OsStr::new("-p"), OsStr::new(tip)]);
        }
        args.extend([OsStr::new("-m"), OsStr::new(&subject)]);
        let commit = self.git(&args, None)?;
        let refspec = format!("{commit}:{}", self.ref_name);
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
            push.ended = Ended::Exit(1);
            push.stdout.clear();
            push.stderr = b"connection closed after remote accepted".to_vec();
            judged = push_outcome(push.ended, &push.stdout, &push.stderr, &refspec);
        }
        let (outcome, said) = judged;
        if outcome == PushOutcome::Ok {
            self.keep_published(&commit);
            self.last_commit = Some(commit);
            failpoints.hit("push.after-ok");
            return Ok(PushOutcome::Ok);
        }
        self.last_error = said;
        Ok(outcome)
    }
}

fn blob_entries(entries: &[(&str, &str)]) -> String {
    entries
        .iter()
        .map(|(name, oid)| format!("100644 blob {oid}\t{name}\n"))
        .collect()
}
