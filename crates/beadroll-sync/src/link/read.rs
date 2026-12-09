use std::ffi::OsStr;

use beadroll_core::text::{shell_quote, strip};
use beadroll_git::{
    MAX_TREE_DEPTH, MAX_TREE_ENTRIES, MAX_TREE_PATH_BYTES, MAX_TREE_RAW_BYTES, NoAnswer, Object,
    Output, TreeEntry, TreeListing, WalkError, commit_tree, list_tree_with_subtrees, local_damage,
    peel_commit, root_tree, walk_tree_with_subtrees,
};

use super::Link;
use crate::error::Error;

impl Link<'_> {
    pub(super) fn fetched_tip(&mut self, mine: &str) -> Result<String, Error> {
        match self.helpers.objects.name(mine) {
            Ok(tip) => Ok(tip),
            Err(_) => self.git(&[OsStr::new("rev-parse"), mine.as_ref()], None),
        }
    }

    pub(super) fn manifest(&mut self, tip: &str) -> Result<Option<Vec<u8>>, Error> {
        let name = format!("{tip}:manifest.json");
        if let Ok(object) = self.helpers.objects.get(&name)
            && object.kind == "blob"
        {
            return Ok(Some(object.data));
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
        tip: &str,
        object: Option<&str>,
        read: &Output,
    ) -> Result<Option<String>, Error> {
        let said = String::from_utf8_lossy(&read.stderr);
        let said = strip(&said);
        if local_damage(said) {
            return Ok(Some(said.to_owned()));
        }
        if let Some(object) = object
            && let Some(unreadable) = self.unreadable(object, read)?
        {
            return Ok(Some(unreadable));
        }
        let present = self.run(&[OsStr::new("cat-file"), "-e".as_ref(), tip.as_ref()])?;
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
        let args = ["rev-list", "--objects", "--no-walk", "--missing=print", tip].map(OsStr::new);
        let listed = self.run(&args)?;
        if !listed.success() {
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

    fn mismatched_root(&self, tip: &str) -> Result<Option<String>, Error> {
        let root = format!("{tip}:");
        let name = self.run(&[OsStr::new("rev-parse"), "--verify".as_ref(), root.as_ref()])?;
        if !name.success() {
            return Ok(None);
        }
        let oid = name.stdout_text();
        let tree = self.run(&[OsStr::new("cat-file"), "tree".as_ref(), oid.as_ref()])?;
        if !tree.success() {
            return Ok(None);
        }
        let object = Object {
            oid,
            kind: "tree".to_owned(),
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
        tip: &str,
        object: Option<&str>,
        args: &[&OsStr],
        read: &Output,
    ) -> Result<Error, Error> {
        Ok(match self.lost(tip, object, read)? {
            Some(lost) => self.damage(&lost),
            None => read.failed(args).into(),
        })
    }

    pub(super) fn listing(&mut self, tip: &str) -> Result<Vec<TreeEntry>, Error> {
        let listing = self.walk_tip(tip)?;
        Ok(self.known.record_listing(tip, listing))
    }

    pub(super) fn walk_tip(&mut self, tip: &str) -> Result<TreeListing, Error> {
        match list_tree_with_subtrees(&mut self.helpers.objects, tip) {
            Ok(listing) => return Ok(listing),
            Err(WalkError::Read(NoAnswer) | WalkError::MalformedCommit) => {}
            Err(error) => return Err(self.kept_walk_error(tip, error)),
        }
        let root = self
            .fallback_root_tree(tip)
            .map_err(|error| self.walk_error(tip, error))?;
        walk_tree_with_subtrees(root, |oid, max_bytes| {
            self.read_object_bounded(tip, oid, Some(max_bytes))
        })
        .map_err(|error| self.walk_error(tip, error))
    }

    fn fallback_root_tree(&self, tip: &str) -> Result<Object, WalkError<Error>> {
        let commit = peel_commit(tip, |oid| self.read_object(tip, oid))?;
        let root_oid = match commit_tree(&commit.data, commit.oid.len()) {
            Some(oid) => oid,
            None => {
                let root_spec = format!("{}:", commit.oid);
                let root_args = [
                    OsStr::new("rev-parse"),
                    "--verify".as_ref(),
                    root_spec.as_ref(),
                ];
                let root = self.run(&root_args).map_err(WalkError::Read)?;
                if !root.success() {
                    return Err(WalkError::Read(
                        self.read_failed(tip, None, &root_args, &root)
                            .map_err(WalkError::Read)?,
                    ));
                }
                root.stdout_text()
            }
        };
        self.read_object_bounded(tip, &root_oid, Some(MAX_TREE_RAW_BYTES))
    }

    fn kept_walk_error(&self, tip: &str, error: WalkError<NoAnswer>) -> Error {
        match error {
            WalkError::Read(NoAnswer) => unreachable_no_answer(tip),
            WalkError::Mismatched { kind, oid } => {
                self.walk_error(tip, WalkError::Mismatched { kind, oid })
            }
            WalkError::TooDeep => self.walk_error(tip, WalkError::TooDeep),
            WalkError::TooLarge => self.walk_error(tip, WalkError::TooLarge),
            WalkError::UnsafeEntry => self.walk_error(tip, WalkError::UnsafeEntry),
            WalkError::Malformed => self.walk_error(tip, WalkError::Malformed),
            WalkError::MalformedCommit => self.walk_error(tip, WalkError::MalformedCommit),
            WalkError::MalformedTag => self.walk_error(tip, WalkError::MalformedTag),
            WalkError::TooManyTags => self.walk_error(tip, WalkError::TooManyTags),
            WalkError::NotCommit { kind } => self.walk_error(tip, WalkError::NotCommit { kind }),
            WalkError::NotTree { kind, oid } => {
                self.walk_error(tip, WalkError::NotTree { kind, oid })
            }
        }
    }

    fn walk_error(&self, tip: &str, error: WalkError<Error>) -> Error {
        match error {
            WalkError::Read(error) => error,
            WalkError::Mismatched { kind, oid } => {
                self.damage(&format!("{kind} {oid} does not hash to its name"))
            }
            WalkError::TooDeep => self.remote_tree_too_deep(tip),
            WalkError::TooLarge => self.remote_tree_too_large(tip),
            WalkError::UnsafeEntry => self.unsafe_remote_tree(tip),
            WalkError::Malformed => self.malformed_remote_tree(tip),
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

    fn remote_tree_too_deep(&self, tip: &str) -> Error {
        Error::GitError(format!(
            "{} on {} at {tip} exceeds the maximum tree depth ({MAX_TREE_DEPTH})",
            self.ref_name,
            self.url_text()
        ))
    }

    fn remote_tree_too_large(&self, tip: &str) -> Error {
        Error::GitError(format!(
            "{} on {} at {tip} exceeds the maximum tree listing size ({MAX_TREE_ENTRIES} entries, \
             {MAX_TREE_PATH_BYTES} path bytes, or {MAX_TREE_RAW_BYTES} raw tree bytes)",
            self.ref_name,
            self.url_text()
        ))
    }

    fn unsafe_remote_tree(&self, tip: &str) -> Error {
        self.remote_tree_damaged(tip, "contains a malformed tree with an unsafe entry name")
    }

    fn malformed_remote_tree(&self, tip: &str) -> Error {
        self.remote_tree_damaged(
            tip,
            "contains a tree with malformed encoding that cannot be parsed",
        )
    }

    fn remote_tree_damaged(&self, tip: &str, reason: &str) -> Error {
        let (shown_ref, url) = (&self.ref_name, self.url_text());
        let quoted_ref = shell_quote(shown_ref);
        let quoted_tip = shell_quote(tip);
        Error::RemoteDamaged(format!(
            "{shown_ref} on {url} at {tip} {reason}; retrying will not help. Inspect and preserve \
             {tip} in that repository before replacing {shown_ref} with a verified clean commit \
             (`git update-ref {quoted_ref} <clean-commit> {quoted_tip}`), or conditionally delete \
             that tip once every contributing machine's journal is accounted for (`git update-ref \
             -d {quoted_ref} {quoted_tip}`)"
        ))
    }

    fn read_object(&self, tip: &str, oid: &str) -> Result<Object, Error> {
        let kind_args = [OsStr::new("cat-file"), OsStr::new("-t"), oid.as_ref()];
        let kind_out = self.run(&kind_args)?;
        if !kind_out.success() {
            return Err(self.read_failed(tip, Some(oid), &kind_args, &kind_out)?);
        }
        let kind = kind_out.stdout_text();
        let read_args = [OsStr::new("cat-file"), kind.as_ref(), oid.as_ref()];
        let raw = self.run(&read_args)?;
        if !raw.success() {
            return Err(self.read_failed(tip, Some(oid), &read_args, &raw)?);
        }
        Ok(Object {
            oid: oid.to_owned(),
            kind,
            data: raw.stdout,
        })
    }

    fn read_object_bounded(
        &self,
        tip: &str,
        sha: &str,
        max_bytes: Option<usize>,
    ) -> Result<Object, WalkError<Error>> {
        let check_args = [OsStr::new("cat-file"), OsStr::new("--batch-check")];
        let checked = self
            .run_input(&check_args, format!("{sha}\n").into_bytes())
            .map_err(WalkError::Read)?;
        if !checked.success() {
            return Err(WalkError::Read(
                self.read_failed(tip, Some(sha), &check_args, &checked)
                    .map_err(WalkError::Read)?,
            ));
        }
        let header = checked.stdout_text();
        let fields: Vec<&str> = header.split(' ').collect();
        let [oid, kind, size_text] = fields.as_slice() else {
            return self.read_object(tip, sha).map_err(WalkError::Read);
        };
        let Some(size) = size_text.parse::<usize>().ok() else {
            return self.read_object(tip, sha).map_err(WalkError::Read);
        };
        if *oid != sha || !matches!(*kind, "blob" | "tree" | "commit" | "tag") {
            return self.read_object(tip, sha).map_err(WalkError::Read);
        }
        if max_bytes.is_some_and(|limit| size > limit) {
            return Err(WalkError::TooLarge);
        }
        let read_args = [OsStr::new("cat-file"), OsStr::new(kind), sha.as_ref()];
        let raw = self.run(&read_args).map_err(WalkError::Read)?;
        if !raw.success() {
            return Err(WalkError::Read(
                self.read_failed(tip, Some(sha), &read_args, &raw)
                    .map_err(WalkError::Read)?,
            ));
        }
        Ok(Object {
            oid: sha.to_owned(),
            kind: (*kind).to_owned(),
            data: raw.stdout,
        })
    }

    fn classify_non_blob(&self, tip: &str, sha: &str, actual: &Object) -> Option<Error> {
        if actual.oid != sha || !actual.matches_name() {
            return Some(self.damage(&format!("{} {sha} does not hash to its name", actual.kind)));
        }
        (actual.kind == "tag").then(|| {
            self.remote_tree_damaged(
                tip,
                &format!("references {} object {sha} as a blob", actual.kind),
            )
        })
    }

    fn wrong_kind_object(
        &self,
        tip: &str,
        sha: &str,
        expected: &str,
    ) -> Result<Option<Object>, Error> {
        let kind_out = self.run(&[OsStr::new("cat-file"), OsStr::new("-t"), sha.as_ref()])?;
        if kind_out.success() && kind_out.stdout_text() != expected {
            return Ok(Some(self.read_object(tip, sha)?));
        }
        Ok(None)
    }

    pub(super) fn blob(&mut self, tip: &str, sha: &str) -> Result<Vec<u8>, Error> {
        if let Ok(object) = self.helpers.objects.get(sha) {
            if object.kind == "blob" && object.oid == sha && object.matches_name() {
                return Ok(object.data);
            }
            if let Some(error) = self.classify_non_blob(tip, sha, &object) {
                return Err(error);
            }
        }
        let args = ["cat-file", "blob", sha].map(OsStr::new);
        let blob = self.run(&args)?;
        if !blob.success() {
            if !blob.killed()
                && let Some(actual) = self.wrong_kind_object(tip, sha, "blob")?
                && let Some(error) = self.classify_non_blob(tip, sha, &actual)
            {
                return Err(error);
            }
            return Err(self.read_failed(tip, Some(sha), &args, &blob)?);
        }
        let object = Object {
            oid: sha.to_owned(),
            kind: "blob".to_owned(),
            data: blob.stdout,
        };
        if object.matches_name() {
            return Ok(object.data);
        }
        if let Some(actual) = self.wrong_kind_object(tip, sha, "blob")?
            && let Some(error) = self.classify_non_blob(tip, sha, &actual)
        {
            return Err(error);
        }
        Err(self.damage(&format!("blob {sha} does not hash to its name")))
    }

    pub(super) fn tip_tree(&mut self, tip: &str) -> Result<String, Error> {
        if let Ok(tree) = root_tree(&mut self.helpers.objects, tip) {
            return Ok(tree.oid);
        }
        let current = format!("{tip}^{{tree}}");
        self.git(&[OsStr::new("rev-parse"), current.as_ref()], None)
    }
}

fn unreachable_no_answer(tip: &str) -> Error {
    Error::GitError(format!("git object reader returned no answer for {tip}"))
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
mod tests {
    use beadroll_git::Ended;

    use super::*;

    fn ended(ended: Ended, stdout: &str, stderr: &str) -> Output {
        Output {
            ended,
            stdout: stdout.into(),
            stderr: stderr.into(),
        }
    }

    #[test]
    fn a_blob_is_unreadable_only_when_git_failed_reading_it_and_types_it_a_blob() {
        let stream = ended(
            Ended::Exit(128),
            "",
            "fatal: unable to stream 02f5 to stdout",
        );
        let killed = ended(Ended::Signal(9), "", "");
        let blob = ended(Ended::Exit(0), "blob\n", "");
        assert!(blob_unreadable(&stream, &blob));
        assert!(!blob_unreadable(&killed, &blob));
        assert!(!blob_unreadable(
            &stream,
            &ended(Ended::Exit(0), "commit\n", "")
        ));
        assert!(!blob_unreadable(
            &stream,
            &ended(Ended::Exit(0), "tree\n", "")
        ));
        assert!(!blob_unreadable(
            &stream,
            &ended(Ended::Exit(128), "", "fatal: bad header")
        ));
        assert!(!blob_unreadable(&stream, &killed));
    }

    #[test]
    fn a_tip_is_missing_when_git_says_so_by_its_own_exit() {
        assert!(tip_missing(&ended(Ended::Exit(1), "", "")));
        assert!(!tip_missing(&ended(Ended::Exit(0), "", "")));
        assert!(!tip_missing(&ended(Ended::Signal(9), "", "")));
    }

    #[test]
    fn a_failed_walk_is_damage_unless_a_signal_ended_it() {
        let short = ended(Ended::Exit(128), "", "fatal: too-short tree object\n");
        assert_eq!(
            walk_failed(&short).as_deref(),
            Some("fatal: too-short tree object")
        );
        let silent = walk_failed(&ended(Ended::Exit(1), "", ""));
        assert_eq!(silent.as_deref(), Some("git rev-list ended with 1"));
        assert_eq!(walk_failed(&ended(Ended::Signal(9), "", "")), None);
    }
}
