use std::collections::{BTreeMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::path::Path;

use beadroll_core::board::BoardManifest;
use beadroll_core::published::{JournalPath, MANIFEST};
use beadroll_core::text::strip;
use beadroll_git::{
    Ended, Env, IoError, KillScope, ObjectFormat, ObjectKind, Oid, PushOutcome, RootEntry,
    board_object_format_mismatch, mktree_z_entry, push_outcome, tree_mode_to_mktree,
};
use beadroll_store::{
    Fired, REMOTE_REF, SegmentDigest, hex_token, layout, relative, repair_board_tail, segment_files,
};

use super::board_cache::check_sync_git_real_dir;
use super::read::allow_fallback;
use super::write::BlobUse;
use super::{Link, LinkKind};
use crate::error::Error;

pub(crate) fn init_bare_repo(
    detached: &Env,
    git_dir: &Path,
    format: ObjectFormat,
) -> Result<(), Error> {
    let args: Vec<OsString> = vec![
        OsString::from("init"),
        OsString::from("--quiet"),
        OsString::from("--bare"),
        OsString::from("--template="),
        OsString::from("--shared=0600"),
        OsString::from(format!("--object-format={format}")),
        git_dir.as_os_str().to_owned(),
    ];
    let out = detached.git(&args).run()?;
    if !out.success() {
        let said = String::from_utf8_lossy(&out.stderr);
        return Err(Error::GitError(strip(&said).to_owned()));
    }
    Ok(())
}

pub(crate) fn ensure_bare_repo(
    detached: &Env,
    git_dir: &Path,
    format: ObjectFormat,
) -> Result<(), Error> {
    check_sync_git_real_dir(git_dir)?;
    let complete = ["HEAD", "config", "objects", "refs"]
        .iter()
        .all(|part| std::fs::symlink_metadata(git_dir.join(part)).is_ok());
    if complete {
        return Ok(());
    }
    if std::fs::symlink_metadata(git_dir).is_ok() {
        return Err(Error::SyncRepoDamaged(format!(
            "board sync cache {} is incomplete",
            git_dir.display()
        )));
    }
    if let Some(parent) = git_dir.parent() {
        match std::fs::symlink_metadata(parent) {
            Ok(meta) if meta.file_type().is_dir() => {}
            Ok(_) => {
                return Err(Error::Store(beadroll_store::Error::Io(IoError::at(
                    &std::io::Error::new(
                        std::io::ErrorKind::NotADirectory,
                        "board store directory is not a real directory",
                    ),
                    parent,
                ))));
            }
            Err(err) => return Err(IoError::at(&err, parent).into()),
        }
    }
    init_bare_repo(detached, git_dir, format)
}

#[derive(Debug)]
pub(crate) enum BoardBuiltTree {
    Unchanged,
    Changed {
        tree: Oid,
        digests: BTreeMap<String, SegmentDigest>,
    },
}

#[derive(Debug)]
pub(crate) enum BoardPushResult {
    Ok,
    Rejected,
    Refused {
        message: String,
    },
    Uncertain {
        message: String,
        error: Option<Error>,
    },
    FailedBeforeStart(Error),
}

impl Link<'_> {
    pub(crate) fn has_commit(&mut self, oid: &Oid) -> Result<bool, Error> {
        match self.helpers.objects.header(oid.as_str()) {
            Ok(header) if header.oid != *oid => {
                return Err(self.damage(&format!("header OID mismatch for commit {oid}")));
            }
            Ok(header) => return Ok(header.kind == ObjectKind::Commit),
            Err(error) => allow_fallback(error)?,
        }
        match self.object_header(oid, None)? {
            Some(header) if header.oid != *oid => {
                Err(self.damage(&format!("header OID mismatch for commit {oid}")))
            }
            Some(header) => Ok(header.kind == ObjectKind::Commit),
            None => Ok(false),
        }
    }

    pub(crate) fn remote_ref_tip(&self) -> Result<Option<Oid>, Error> {
        if matches!(self.kind, LinkKind::Board(_)) {
            check_sync_git_real_dir(&self.git_dir)?;
        }
        let out = self.run(&[
            OsStr::new("rev-parse"),
            OsStr::new("--verify"),
            OsStr::new("--quiet"),
            OsStr::new(REMOTE_REF),
        ])?;
        if !out.success() {
            return Ok(None);
        }
        Ok(Some(Self::parse_oid(&out.stdout_text())?))
    }

    pub(crate) fn is_ancestor(&mut self, ancestor: &Oid, descendant: &Oid) -> Result<bool, Error> {
        let out = self.run(&[
            OsStr::new("merge-base"),
            OsStr::new("--is-ancestor"),
            ancestor.as_ref(),
            descendant.as_ref(),
        ])?;
        match out.ended {
            Ended::Exit(0) => Ok(true),
            Ended::Exit(1) => Ok(false),
            _ => {
                let said = String::from_utf8_lossy(&out.stderr);
                let said = strip(&said);
                if super::board::is_board_local_fs_error(&self.git_dir, said) {
                    return Err(Error::GitError(format!(
                        "git merge-base --is-ancestor failed: {said}"
                    )));
                }
                if self.is_local_damage(said) {
                    return Err(self.damage(said));
                }
                let desc_ok = self.run(&[
                    OsStr::new("cat-file"),
                    OsStr::new("-e"),
                    descendant.as_ref(),
                ])?;
                if !desc_ok.success() {
                    let desc_said = String::from_utf8_lossy(&desc_ok.stderr);
                    let desc_said = strip(&desc_said);
                    if desc_ok.killed()
                        || super::board::is_board_local_fs_error(&self.git_dir, desc_said)
                    {
                        let detail = if desc_said.is_empty() {
                            said
                        } else {
                            desc_said
                        };
                        return Err(Error::GitError(format!(
                            "git merge-base --is-ancestor failed: {detail}"
                        )));
                    }
                    return Err(self.damage(&format!(
                        "fetched commit {descendant} is missing from sync.git"
                    )));
                }
                let anc_check =
                    self.run(&[OsStr::new("cat-file"), OsStr::new("-e"), ancestor.as_ref()])?;
                let anc_said = String::from_utf8_lossy(&anc_check.stderr);
                let anc_said = strip(&anc_said);
                if super::board::is_board_local_fs_error(&self.git_dir, anc_said) {
                    return Err(Error::GitError(format!(
                        "git merge-base --is-ancestor failed: {anc_said}"
                    )));
                }
                if self.is_local_damage(anc_said) {
                    return Err(self.damage(anc_said));
                }
                if !anc_check.success() && !anc_check.killed() {
                    return Ok(false);
                }
                Err(Error::GitError(format!(
                    "git merge-base --is-ancestor failed: {said}"
                )))
            }
        }
    }

    pub(crate) fn build_initial_board_tree(
        &mut self,
        manifest: &BoardManifest,
    ) -> Result<Oid, Error> {
        let manifest_oid = self.blob_of(manifest.encode()?)?;
        let empty_events = self.make_tree(String::new())?;
        self.build_board_root_tree(&empty_events, &manifest_oid, &[])
    }

    pub(crate) fn build_board_tree(&mut self, tip: &Oid) -> Result<BoardBuiltTree, Error> {
        let object_format = self.pinned_object_format().ok_or_else(|| {
            Error::Validation("build_board_tree requires a board link".to_owned())
        })?;
        for path in segment_files(self.ws)? {
            if JournalPath::is_canonical_segment(&relative(self.ws, &path)) {
                repair_board_tail(&path, &self.ws.settings.clock, &self.ws.settings.failpoints)?;
            }
        }
        let hashed_before = self.hashed.len();
        let mut local = self.local_board_blobs(BlobUse::Publication, object_format)?;
        self.save_memo();
        let remembered = self.hashed.len() - hashed_before < local.len();
        let mut blobs: BTreeMap<String, Oid> = local
            .iter()
            .map(|(path, (oid, _))| (path.clone(), oid.clone()))
            .collect();
        let extras = self.known.board_extras().to_vec();
        self.verify_board_root_listing(tip)?;
        let manifest_oid = self.known.manifest_oid().cloned().ok_or_else(|| {
            Error::ManifestMissing(format!(
                "{} on {} at {tip} has no manifest",
                self.ref_name,
                self.url_text()
            ))
        })?;
        let digests_of = |map: &BTreeMap<String, (Oid, u64)>| -> BTreeMap<String, SegmentDigest> {
            map.iter()
                .map(|(path, (oid, len))| {
                    (
                        path.clone(),
                        SegmentDigest {
                            len: *len,
                            oid: oid.clone(),
                        },
                    )
                })
                .collect()
        };
        if self
            .known
            .matches_listed_for_board(tip, &manifest_oid, &blobs, &extras)
        {
            return Ok(BoardBuiltTree::Unchanged);
        }
        let reused = self.reused_trees.len();
        let events = match self.events_tree_for_board(&blobs, &extras) {
            Err(error)
                if (remembered || self.reused_trees.len() > reused)
                    && !error.interrupted()
                    && !matches!(error, Error::SyncRepoDamaged(_) | Error::Validation(_)) =>
            {
                self.forget_blobs();
                self.known.forget_trees();
                local = self.local_board_blobs(BlobUse::Publication, object_format)?;
                blobs = local
                    .iter()
                    .map(|(path, (oid, _))| (path.clone(), oid.clone()))
                    .collect();
                self.events_tree_for_board(&blobs, &extras)?
            }
            built => built?,
        };
        let tree = self.build_board_root_tree(&events, &manifest_oid, &extras)?;
        let digests = digests_of(&local);
        if self.tip_tree(tip)? == tree {
            Ok(BoardBuiltTree::Unchanged)
        } else {
            Ok(BoardBuiltTree::Changed { tree, digests })
        }
    }

    fn build_board_root_tree(
        &mut self,
        events_oid: &Oid,
        manifest_oid: &Oid,
        extras: &[RootEntry],
    ) -> Result<Oid, Error> {
        let mut raw = Vec::new();
        raw.extend_from_slice(
            &mktree_z_entry(
                "040000",
                ObjectKind::Tree,
                events_oid,
                layout::EVENTS.as_bytes(),
            )
            .map_err(|_| Error::GitError("invalid board events tree entry".into()))?,
        );
        raw.extend_from_slice(
            &mktree_z_entry(
                "100644",
                ObjectKind::Blob,
                manifest_oid,
                MANIFEST.as_bytes(),
            )
            .map_err(|_| Error::GitError("invalid board manifest tree entry".into()))?,
        );
        let mut seen = HashSet::new();
        seen.insert(layout::EVENTS.as_bytes());
        seen.insert(MANIFEST.as_bytes());
        for extra in extras {
            if !seen.insert(extra.name.as_slice()) {
                return Err(Error::RemoteDamaged(format!(
                    "{} on {} contains duplicate top-level tree entry names",
                    self.ref_name,
                    self.url_text()
                )));
            }
            let Some((mode_str, kind)) = tree_mode_to_mktree(extra.mode) else {
                return Err(Error::RemoteDamaged(format!(
                    "{} on {} contains top-level entry with unsupported Git tree mode {:o}",
                    self.ref_name,
                    self.url_text(),
                    extra.mode
                )));
            };
            let entry = mktree_z_entry(mode_str, kind, &extra.oid, &extra.name).map_err(|_| {
                Error::RemoteDamaged(format!(
                    "{} on {} contains an unsafe top-level tree entry name",
                    self.ref_name,
                    self.url_text()
                ))
            })?;
            raw.extend_from_slice(&entry);
        }
        self.make_tree_z(raw)
    }

    pub(crate) fn build_board_commit(
        &mut self,
        parent: Option<&Oid>,
        tree: &Oid,
        note: &str,
    ) -> Result<Oid, Error> {
        let subject = format!("bead {note} {}", hex_token(12));
        let mut args: Vec<&OsStr> = vec![OsStr::new("commit-tree"), OsStr::new(tree)];
        if let Some(parent) = parent {
            args.extend([OsStr::new("-p"), OsStr::new(parent)]);
        }
        args.extend([OsStr::new("-m"), OsStr::new(&subject)]);
        self.git_oid(&args, None)
    }

    pub(crate) fn push_board_commit(
        &mut self,
        commit: &Oid,
        lease_expected: Option<&Oid>,
    ) -> BoardPushResult {
        if let LinkKind::Board(board) = &mut self.kind {
            board.last_push_format_mismatch = false;
        }
        let failpoints = std::sync::Arc::clone(&self.ws.settings.failpoints);
        failpoints.hit("publish.before");
        if let Some(Fired::Error(code)) = failpoints.hit("publish.result") {
            let error = Error::injected(code, "publish.result");
            return match code {
                beadroll_core::code::Code::RemoteUnreachable => BoardPushResult::Uncertain {
                    message: error.to_string(),
                    error: Some(error),
                },
                _ => BoardPushResult::FailedBeforeStart(error),
            };
        }
        let refspec = format!("{commit}:{}", self.ref_name);
        let lease = match lease_expected {
            Some(expected) => format!("--force-with-lease={}:{expected}", self.ref_name),
            None => format!("--force-with-lease={}:", self.ref_name),
        };
        failpoints.hit("push.before");
        if let Err(err) = self.verify_board_endpoint() {
            return BoardPushResult::FailedBeforeStart(err);
        }
        let mut started = false;
        let pushed = self
            .env
            .git([
                OsStr::new("push"),
                OsStr::new("--porcelain"),
                OsStr::new("--no-verify"),
                OsStr::new(&lease),
                OsStr::new("--"),
                OsStr::new(&self.remote_name),
                OsStr::new(&refspec),
            ])
            .timeout(self.ws.settings.net_timeout)
            .reap(KillScope::ProcessGroup)
            .run_on_start(|| started = true);
        let mut push = match pushed {
            Ok(push) => push,
            Err(error @ beadroll_git::Error::Timeout { .. }) => {
                let msg = self.redact_output(&error.to_string());
                self.last_error = msg.clone();
                return BoardPushResult::Uncertain {
                    message: msg,
                    error: Some(error.into()),
                };
            }
            Err(error) if started => {
                let msg = self.redact_output(&error.to_string());
                self.last_error = msg.clone();
                return BoardPushResult::Uncertain {
                    message: msg,
                    error: Some(error.into()),
                };
            }
            Err(error) => return BoardPushResult::FailedBeforeStart(error.into()),
        };
        let raw_push_stderr = String::from_utf8_lossy(&push.stderr);
        let push_format_mismatch = board_object_format_mismatch(&raw_push_stderr);
        let mut judged = push_outcome(push.ended, &push.stdout, &push.stderr, &refspec);
        if failpoints.hit("push.reply") == Some(Fired::FailReply) && judged.0 == PushOutcome::Ok {
            push.ended = Ended::Exit(1);
            push.stdout.clear();
            push.stderr = b"connection closed after remote accepted".to_vec();
            judged = push_outcome(push.ended, &push.stdout, &push.stderr, &refspec);
        }
        let (outcome, said) = judged;
        if outcome == PushOutcome::Ok {
            self.last_commit = Some(commit.to_owned());
            failpoints.hit("push.after-ok");
            return BoardPushResult::Ok;
        }
        if let LinkKind::Board(board) = &mut self.kind {
            board.last_push_format_mismatch = push_format_mismatch;
        }
        let redacted = self.redact_output(&said);
        self.last_error = redacted.clone();
        match outcome {
            PushOutcome::Ok => BoardPushResult::Ok,
            PushOutcome::Rejected => BoardPushResult::Rejected,
            PushOutcome::Refused => BoardPushResult::Refused { message: redacted },
            PushOutcome::Uncertain => BoardPushResult::Uncertain {
                message: redacted,
                error: None,
            },
        }
    }

    pub(crate) fn format_mismatch_hint(&self) -> Option<String> {
        let matched = match &self.kind {
            LinkKind::Board(board) => board.last_push_format_mismatch,
            LinkKind::Tracker { .. } => false,
        };
        if matched {
            let suggested = match self.pinned_object_format() {
                Some(ObjectFormat::Sha1) => "sha256",
                Some(ObjectFormat::Sha256) => "sha1",
                None => return None,
            };
            Some(format!(
                "remote object format does not match; re-run with `--object-format {suggested}`"
            ))
        } else {
            None
        }
    }
}
