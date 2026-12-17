use std::ffi::OsStr;

use beadroll_core::published::MANIFEST;
use beadroll_core::text::{shell_quote, strip};
use beadroll_git::{
    MAX_PEEL_OBJECT_BYTES, MAX_TREE_DEPTH, MAX_TREE_ENTRIES, MAX_TREE_PATH_BYTES,
    MAX_TREE_RAW_BYTES, Object, ObjectHeader, ObjectKind, Oid, Output, ReadError, TreeEntry,
    TreeListing, WalkError, commit_tree, list_tree_with_subtrees, peel_commit, root_tree,
    walk_tree_with_subtrees,
};

use super::{JournalFormat, Link};
use crate::error::Error;

pub(super) enum BoundedBlob {
    Bytes(Vec<u8>),
    TooLarge,
}

pub(super) fn allow_fallback(error: ReadError) -> Result<(), Error> {
    match error {
        ReadError::Missing | ReadError::Rejected | ReadError::BrokenSession => Ok(()),
        ReadError::Cancelled => Err(beadroll_store::Error::Cancelled.into()),
        ReadError::Timeout => Err(beadroll_store::Error::Timeout.into()),
    }
}

impl Link<'_> {
    pub(super) fn fetched_tip(&mut self, mine: &str) -> Result<Oid, Error> {
        match self.helpers.objects.name(mine) {
            Ok(tip) => Ok(tip),
            Err(error) => {
                allow_fallback(error)?;
                self.git_oid(&[OsStr::new("rev-parse"), mine.as_ref()], None)
            }
        }
    }

    pub(super) fn manifest(&mut self, tip: &Oid) -> Result<Option<Vec<u8>>, Error> {
        let name = format!("{tip}:{MANIFEST}");
        match self.helpers.objects.get(&name) {
            Ok(object) if object.kind == ObjectKind::Blob => return Ok(Some(object.data)),
            Ok(_) => {}
            Err(error) => allow_fallback(error)?,
        }
        let manifest = self.run(&[OsStr::new("cat-file"), "blob".as_ref(), name.as_ref()])?;
        if manifest.success() {
            return Ok(Some(manifest.stdout));
        }
        match self.lost(tip, Some(&name), &manifest)? {
            Some(lost) => Err(self.damage(&lost)),
            None => Ok(None),
        }
    }

    pub(super) fn lost(
        &self,
        tip: &Oid,
        object: Option<&str>,
        read: &Output,
    ) -> Result<Option<String>, Error> {
        if self.is_board_local_fs_output(read) {
            return Ok(None);
        }
        let said = String::from_utf8_lossy(&read.stderr);
        let said = strip(&said);
        if self.is_local_damage(said) {
            return Ok(Some(said.to_owned()));
        }
        if let Some(object) = object
            && let Some(unreadable) = self.unreadable(object, read)?
        {
            return Ok(Some(unreadable));
        }
        let present = self.run(&[OsStr::new("cat-file"), "-e".as_ref(), tip.as_ref()])?;
        if !present.success() && self.is_board_local_fs_output(&present) {
            return Ok(None);
        }
        if tip_missing(&present) {
            return Ok(Some(format!("the fetched commit {tip} is missing")));
        }
        if !present.success() {
            return Ok(None);
        }
        if !read.killed()
            && let Some(mismatch) = self.mismatched_root(tip)?
        {
            return Ok(Some(mismatch));
        }
        let args = [
            "rev-list",
            "--objects",
            "--no-walk",
            "--missing=print",
            tip.as_str(),
        ]
        .map(OsStr::new);
        let listed = self.run(&args)?;
        if !listed.success() {
            if self.is_board_local_fs_output(&listed) {
                return Ok(None);
            }
            return Ok(walk_failed(&listed));
        }
        let listed = String::from_utf8_lossy(&listed.stdout);
        let missing: Vec<&str> = listed
            .lines()
            .filter_map(|line| line.strip_prefix('?'))
            .collect();
        if missing.is_empty() {
            return Ok(None);
        }
        Ok(Some(format!(
            "objects the fetched commit {tip} reaches are missing: {}",
            missing.join(", ")
        )))
    }

    pub(super) fn mismatched_root(&self, tip: &Oid) -> Result<Option<String>, Error> {
        self.mismatched_root_bounded(tip, MAX_TREE_RAW_BYTES)
    }

    pub(super) fn mismatched_root_bounded(
        &self,
        tip: &Oid,
        max_tree_bytes: usize,
    ) -> Result<Option<String>, Error> {
        let root = format!("{tip}:");
        let name = self.run(&[OsStr::new("rev-parse"), "--verify".as_ref(), root.as_ref()])?;
        if !name.success() {
            return Ok(None);
        }
        let oid = Self::parse_oid(&name.stdout_text())?;
        let Some(header) = self.object_header(&oid, None)? else {
            return Ok(None);
        };
        if header.exceeds(max_tree_bytes) {
            return Err(self.remote_tree_too_large(tip));
        }
        let tree = self.run(&[OsStr::new("cat-file"), "tree".as_ref(), oid.as_ref()])?;
        if !tree.success() {
            return Ok(None);
        }
        let object = Object {
            oid,
            kind: ObjectKind::Tree,
            data: tree.stdout,
        };
        Ok((!object.matches_name())
            .then(|| format!("root tree {} does not hash to its name", object.oid)))
    }

    fn unreadable(&self, object: &str, read: &Output) -> Result<Option<String>, Error> {
        let present = self.run(&[OsStr::new("cat-file"), "-e".as_ref(), object.as_ref()])?;
        if !present.success() {
            return Ok(None);
        }
        let kind = self.run(&[OsStr::new("cat-file"), "-t".as_ref(), object.as_ref()])?;
        if !blob_unreadable(read, &kind) {
            return Ok(None);
        }
        let said = String::from_utf8_lossy(&read.stderr);
        Ok(Some(format!(
            "{object} is in sync.git, but git cannot read it: {}",
            strip(&said)
        )))
    }

    fn read_failed(
        &self,
        tip: &Oid,
        object: Option<&Oid>,
        args: &[&OsStr],
        read: &Output,
    ) -> Error {
        match self.lost(tip, object.map(Oid::as_str), read) {
            Ok(Some(lost)) => self.damage(&lost),
            Ok(None) => read.failed(args).into(),
            Err(error) => error,
        }
    }

    fn read_from_tip(
        &self,
        tip: &Oid,
        object: Option<&Oid>,
        args: &[&OsStr],
    ) -> Result<Output, Error> {
        let output = self.run(args)?;
        if output.success() {
            Ok(output)
        } else {
            Err(self.read_failed(tip, object, args, &output))
        }
    }

    pub(crate) fn listing(&mut self, tip: &Oid) -> Result<Vec<TreeEntry>, Error> {
        let listing = self.walk_tip(tip)?;
        let format = self.format();
        let files = self.known.record_listing_for(tip, listing, format);
        if format == JournalFormat::Board {
            self.verify_board_root_listing(tip)?;
        }
        Ok(files)
    }

    pub(super) fn walk_tip(&mut self, tip: &Oid) -> Result<TreeListing, Error> {
        if self.format() == JournalFormat::Board {
            return self.walk_board_tip(tip);
        }
        match list_tree_with_subtrees(&mut self.helpers.objects, tip) {
            Ok(listing) => return Ok(listing),
            Err(WalkError::Read(error)) => allow_fallback(error)?,
            Err(WalkError::MalformedCommit) => {}
            Err(error) => {
                return Err(self.walk_error(
                    tip,
                    error.map_read(|error| Error::GitError(error.to_string())),
                ));
            }
        }
        let root = self
            .fallback_root_tree(tip)
            .map_err(|error| self.walk_error(tip, error))?;
        walk_tree_with_subtrees(root, |oid, max_bytes| {
            self.read_object_bounded(tip, oid, max_bytes)
        })
        .map_err(|error| self.walk_error(tip, error))
    }

    pub(super) fn fallback_root_tree(&self, tip: &Oid) -> Result<Object, WalkError<Error>> {
        let commit = peel_commit(tip, |oid, max_bytes| {
            self.read_object_bounded(tip, oid, max_bytes)
        })?;
        let root_oid = match commit_tree(&commit.data, commit.oid.format()) {
            Some(oid) => oid,
            None => {
                let root_spec = format!("{}:", commit.oid);
                let root_args = [
                    OsStr::new("rev-parse"),
                    "--verify".as_ref(),
                    root_spec.as_ref(),
                ];
                let root = self
                    .read_from_tip(tip, None, &root_args)
                    .map_err(WalkError::Read)?;
                Self::parse_oid(&root.stdout_text()).map_err(WalkError::Read)?
            }
        };
        self.read_object_bounded(tip, &root_oid, MAX_TREE_RAW_BYTES)
    }

    pub(super) fn walk_error(&self, tip: &Oid, error: WalkError<Error>) -> Error {
        match error {
            WalkError::Read(error) => error,
            WalkError::Mismatched { kind, oid } => {
                self.damage(&format!("{kind} {oid} does not hash to its name"))
            }
            WalkError::TooDeep => self.remote_tree_too_deep(tip),
            WalkError::TooLarge => self.remote_tree_too_large(tip),
            WalkError::UnsafeEntry => {
                self.remote_tree_damaged(tip, "contains a malformed tree with an unsafe entry name")
            }
            WalkError::Malformed => self.remote_tree_damaged(
                tip,
                "contains a tree with malformed encoding that cannot be parsed",
            ),
            WalkError::MalformedCommit => {
                self.remote_tree_damaged(tip, "points to a malformed commit object")
            }
            WalkError::MalformedTag => {
                self.remote_tree_damaged(tip, "points to a malformed tag object")
            }
            WalkError::TooManyTags => {
                self.remote_tree_damaged(tip, "has too many chained tag objects")
            }
            WalkError::NotCommit { kind } => self.remote_tree_damaged(
                tip,
                &format!("points to a {kind} object instead of a commit"),
            ),
            WalkError::NotTree { kind, oid } => {
                self.remote_tree_damaged(tip, &format!("references {kind} object {oid} as a tree"))
            }
        }
    }

    fn remote_tree_too_deep(&self, tip: &Oid) -> Error {
        Error::GitError(format!(
            "{} on {} at {tip} exceeds the maximum tree depth ({MAX_TREE_DEPTH})",
            self.ref_name,
            self.url_text()
        ))
    }

    fn remote_tree_too_large(&self, tip: &Oid) -> Error {
        Error::GitError(format!(
            "{} on {} at {tip} exceeds the maximum tree listing size ({MAX_TREE_ENTRIES} entries, \
             {MAX_TREE_PATH_BYTES} path bytes, {MAX_TREE_RAW_BYTES} raw tree bytes, or \
             {MAX_PEEL_OBJECT_BYTES} commit/tag bytes)",
            self.ref_name,
            self.url_text()
        ))
    }

    pub(super) fn remote_tree_damaged(&self, tip: &Oid, reason: &str) -> Error {
        let (shown_ref, url) = (&self.ref_name, self.url_text());
        let quoted_ref = shell_quote(shown_ref);
        let quoted_tip = shell_quote(tip.as_str());
        let message = match self.format() {
            JournalFormat::Tracker => format!(
                "{shown_ref} on {url} at {tip} {reason}; retrying will not help. Inspect and \
                 preserve {tip} in that repository before replacing {shown_ref} with a verified \
                 clean commit (`git update-ref {quoted_ref} <clean-commit> {quoted_tip}`), or \
                 conditionally delete that tip once every contributing machine's journal is \
                 accounted for (`git update-ref -d {quoted_ref} {quoted_tip}`)"
            ),
            JournalFormat::Board => format!(
                "{shown_ref} on {url} at {tip} {reason}; retrying will not help. Inspect and \
                 preserve {tip} in that repository before replacing {shown_ref} with a verified \
                 clean commit (`git update-ref {quoted_ref} <clean-commit> {quoted_tip}`)"
            ),
        };
        Error::RemoteDamaged(message)
    }

    pub(super) fn read_object(&self, tip: &Oid, oid: &Oid) -> Result<Object, Error> {
        let kind_args = [OsStr::new("cat-file"), OsStr::new("-t"), oid.as_ref()];
        let kind_out = self.read_from_tip(tip, Some(oid), &kind_args)?;
        let kind = ObjectKind::parse(&kind_out.stdout_text()).ok_or_else(|| {
            Error::GitError(format!("git reported an unknown object kind for {oid}"))
        })?;
        self.read_typed_object(tip, oid, kind)
    }

    fn read_typed_object(&self, tip: &Oid, oid: &Oid, kind: ObjectKind) -> Result<Object, Error> {
        let args = ["cat-file", kind.as_str(), oid.as_str()].map(OsStr::new);
        let raw = self.read_from_tip(tip, Some(oid), &args)?;
        Ok(Object {
            oid: oid.to_owned(),
            kind,
            data: raw.stdout,
        })
    }

    pub(super) fn object_header(
        &self,
        oid: &Oid,
        required_at: Option<&Oid>,
    ) -> Result<Option<ObjectHeader>, Error> {
        let args = [OsStr::new("cat-file"), OsStr::new("--batch-check")];
        let checked = self.run_input(&args, format!("{oid}\n").into_bytes())?;
        if checked.success() {
            return Ok(ObjectHeader::for_object(&checked.stdout_text(), oid));
        }
        // A probe during failure diagnosis must not start another diagnosis.
        match required_at {
            Some(tip) => Err(self.read_failed(tip, Some(oid), &args, &checked)),
            None => Ok(None),
        }
    }

    pub(super) fn read_object_bounded(
        &self,
        tip: &Oid,
        sha: &Oid,
        max_bytes: usize,
    ) -> Result<Object, WalkError<Error>> {
        let Some(header) = self
            .object_header(sha, Some(tip))
            .map_err(WalkError::Read)?
        else {
            return self.read_object(tip, sha).map_err(WalkError::Read);
        };
        if header.exceeds(max_bytes) {
            return Err(WalkError::TooLarge);
        }
        self.read_typed_object(tip, sha, header.kind)
            .map_err(WalkError::Read)
    }

    fn accept_blob_object(
        &self,
        tip: &Oid,
        sha: &Oid,
        object: Object,
    ) -> Result<Option<Vec<u8>>, Error> {
        if &object.oid != sha || !object.matches_name() {
            return Err(self.damage(&format!("{} {sha} does not hash to its name", object.kind)));
        }
        match object.kind {
            ObjectKind::Blob => Ok(Some(object.data)),
            ObjectKind::Tag => Err(self.remote_tree_damaged(
                tip,
                &format!("references {} object {sha} as a blob", object.kind),
            )),
            ObjectKind::Commit | ObjectKind::Tree => Ok(None),
        }
    }

    fn check_non_blob(&self, tip: &Oid, sha: &Oid) -> Result<(), Error> {
        let kind = self.run(&[OsStr::new("cat-file"), OsStr::new("-t"), sha.as_ref()])?;
        if kind.success() && kind.stdout_text() != ObjectKind::Blob.as_str() {
            let actual = self.read_object(tip, sha)?;
            return self.accept_blob_object(tip, sha, actual).map(drop);
        }
        Ok(())
    }

    pub(crate) fn blob(&mut self, tip: &Oid, sha: &Oid) -> Result<Vec<u8>, Error> {
        match self.helpers.objects.get(sha.as_str()) {
            Ok(object) => {
                if let Some(data) = self.accept_blob_object(tip, sha, object)? {
                    return Ok(data);
                }
            }
            Err(error) => allow_fallback(error)?,
        }
        let args = ["cat-file", "blob", sha.as_str()].map(OsStr::new);
        let blob = self.run(&args)?;
        if !blob.success() {
            if !blob.killed() {
                self.check_non_blob(tip, sha)?;
            }
            return Err(self.read_failed(tip, Some(sha), &args, &blob));
        }
        let object = Object {
            oid: sha.to_owned(),
            kind: ObjectKind::Blob,
            data: blob.stdout,
        };
        if object.matches_name() {
            return Ok(object.data);
        }
        self.check_non_blob(tip, sha)?;
        Err(self.damage(&format!("blob {sha} does not hash to its name")))
    }

    pub(super) fn blob_bounded(
        &mut self,
        tip: &Oid,
        sha: &Oid,
        max_bytes: usize,
    ) -> Result<BoundedBlob, Error> {
        match self.helpers.objects.get_bounded(sha, max_bytes) {
            Ok(object) => {
                if let Some(data) = self.accept_blob_object(tip, sha, object)? {
                    return Ok(BoundedBlob::Bytes(data));
                }
            }
            Err(WalkError::TooLarge) => return Ok(BoundedBlob::TooLarge),
            Err(WalkError::Read(error)) => allow_fallback(error)?,
            Err(_) => {}
        }
        match self.read_object_bounded(tip, sha, max_bytes) {
            Ok(object) => {
                if object.data.len() > max_bytes {
                    return Ok(BoundedBlob::TooLarge);
                }
                if let Some(data) = self.accept_blob_object(tip, sha, object)? {
                    return Ok(BoundedBlob::Bytes(data));
                }
                let args = ["cat-file", "blob", sha.as_str()].map(OsStr::new);
                let blob = self.run(&args)?;
                Err(self.read_failed(tip, Some(sha), &args, &blob))
            }
            Err(WalkError::TooLarge) => Ok(BoundedBlob::TooLarge),
            Err(error) => Err(self.walk_error(tip, error)),
        }
    }

    pub(super) fn tip_tree(&mut self, tip: &Oid) -> Result<Oid, Error> {
        match root_tree(&mut self.helpers.objects, tip) {
            Ok(tree) => return Ok(tree.oid),
            Err(WalkError::Read(error)) => allow_fallback(error)?,
            Err(_) => {}
        }
        let current = format!("{tip}^{{tree}}");
        self.git_oid(&[OsStr::new("rev-parse"), current.as_ref()], None)
    }
}

fn tip_missing(present: &Output) -> bool {
    !present.success() && !present.killed()
}

fn blob_unreadable(read: &Output, kind: &Output) -> bool {
    !read.killed() && kind.success() && kind.stdout_text() == "blob"
}

fn walk_failed(listed: &Output) -> Option<String> {
    if listed.killed() {
        return None;
    }
    let said = String::from_utf8_lossy(&listed.stderr);
    let said = strip(&said);
    Some(if said.is_empty() {
        format!("git rev-list ended with {}", listed.ended)
    } else {
        said.to_owned()
    })
}

#[cfg(test)]
mod tests;
