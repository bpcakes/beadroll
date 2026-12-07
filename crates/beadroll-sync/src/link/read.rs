use std::ffi::OsStr;

use beadroll_core::id::is_replica_id;
use beadroll_core::text::{is_lower_hex, shell_quote, strip};
use beadroll_git::{
    MAX_TREE_DEPTH, Object, Output, TreeEntry, TreeListError, TreeListing, WalkError,
    list_tree_with_subtrees, local_damage, root_tree, walk_tree_with_subtrees,
};
use beadroll_store::layout;

use super::{Link, attempt_shaped, segment_shaped};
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

    fn record_listing(&mut self, listing: TreeListing) -> Vec<TreeEntry> {
        let missing_events = !listing.subtrees.contains_key(layout::EVENTS.as_bytes());
        let collides_with_journal_file = listing.subtrees.keys().any(|path| {
            std::str::from_utf8(path).is_ok_and(|path| {
                path == "manifest.json" || segment_shaped(path) || attempt_shaped(path)
            })
        });
        let collides_with_journal_dir = listing
            .files
            .iter()
            .any(|entry| std::str::from_utf8(&entry.path).is_ok_and(is_reserved_journal_dir));
        self.known.listed_trees(listing.subtrees);
        if listing.non_canonical
            || missing_events
            || collides_with_journal_file
            || collides_with_journal_dir
        {
            self.known.mark_non_canonical();
        }
        listing.files
    }

    pub(super) fn listing(&mut self, tip: &str) -> Result<Vec<TreeEntry>, Error> {
        if let Ok(commit) = self.helpers.objects.get(tip) {
            match list_tree_with_subtrees(&mut self.helpers.objects, &commit) {
                Ok(listing) => return Ok(self.record_listing(listing)),
                Err(TreeListError::UnsafeEntry) => return Err(self.unsafe_remote_tree(tip)),
                Err(TreeListError::TooDeep) => return Err(self.remote_tree_too_deep(tip)),
                Err(TreeListError::NoAnswer) => {}
            }
        }
        let commit_oid = self.verify_tip_commit(tip)?;
        let root_spec = format!("{commit_oid}:");
        let root_args = [
            OsStr::new("rev-parse"),
            "--verify".as_ref(),
            root_spec.as_ref(),
        ];
        let root = self.run(&root_args)?;
        if !root.success() {
            return Err(self.read_failed(tip, None, &root_args, &root)?);
        }
        let root_oid = root.stdout_text();
        let root_object = self.read_tree_object(tip, &root_oid)?;
        match walk_tree_with_subtrees(&root_object, |oid| self.read_tree_object(tip, oid)) {
            Ok(listing) => Ok(self.record_listing(listing)),
            Err(WalkError::Read(error)) => Err(error),
            Err(WalkError::Mismatched { oid }) => {
                Err(self.damage(&format!("tree {oid} does not hash to its name")))
            }
            Err(WalkError::TooDeep) => Err(self.remote_tree_too_deep(tip)),
            Err(WalkError::UnsafeEntry) => Err(self.unsafe_remote_tree(tip)),
            Err(WalkError::Malformed) => Err(self.malformed_remote_tree(tip)),
        }
    }

    fn verify_tip_commit(&self, tip: &str) -> Result<String, Error> {
        let mut current = tip.to_owned();
        for _ in 0..16 {
            let kind_args = [OsStr::new("cat-file"), OsStr::new("-t"), current.as_ref()];
            let kind_out = self.run(&kind_args)?;
            if !kind_out.success() {
                return Err(self.read_failed(tip, Some(&current), &kind_args, &kind_out)?);
            }
            let kind = kind_out.stdout_text();
            let read_args = [OsStr::new("cat-file"), kind.as_ref(), current.as_ref()];
            let raw = self.run(&read_args)?;
            if !raw.success() {
                return Err(self.read_failed(tip, Some(&current), &read_args, &raw)?);
            }
            let object = Object {
                oid: current.clone(),
                kind,
                data: raw.stdout,
            };
            if !object.matches_name() {
                return Err(self.damage(&format!(
                    "{} {current} does not hash to its name",
                    object.kind
                )));
            }
            match object.kind.as_str() {
                "commit" => return Ok(current),
                "tag" => {
                    let Some(next) = tag_target(&object.data, current.len()) else {
                        return Err(
                            self.remote_tree_damaged(tip, "points to a malformed tag object")
                        );
                    };
                    current = next;
                }
                other => {
                    return Err(self.remote_tree_damaged(
                        tip,
                        &format!("points to a {other} object instead of a commit"),
                    ));
                }
            }
        }
        Err(self.remote_tree_damaged(tip, "has too many chained tag objects"))
    }

    fn remote_tree_too_deep(&self, tip: &str) -> Error {
        Error::GitError(format!(
            "{} on {} at {tip} exceeds the maximum tree depth ({MAX_TREE_DEPTH})",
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

    fn read_tree_object(&mut self, tip: &str, sha: &str) -> Result<Object, Error> {
        if let Ok(object) = self.helpers.objects.get(sha)
            && object.kind == "tree"
            && object.oid == sha
        {
            return Ok(object);
        }
        let args = ["cat-file", "tree", sha].map(OsStr::new);
        let tree = self.run(&args)?;
        if !tree.success() {
            return Err(self.read_failed(tip, None, &args, &tree)?);
        }
        Ok(Object {
            oid: sha.to_owned(),
            kind: "tree".to_owned(),
            data: tree.stdout,
        })
    }

    pub(super) fn blob(&mut self, tip: &str, sha: &str) -> Result<Vec<u8>, Error> {
        if let Ok(object) = self.helpers.objects.get(sha)
            && object.kind == "blob"
        {
            return Ok(object.data);
        }
        let args = ["cat-file", "blob", sha].map(OsStr::new);
        let blob = self.run(&args)?;
        if !blob.success() {
            return Err(self.read_failed(tip, Some(sha), &args, &blob)?);
        }
        Ok(blob.stdout)
    }

    pub(super) fn tip_tree(&mut self, tip: &str) -> Result<String, Error> {
        if let Ok(commit) = self.helpers.objects.get(tip)
            && let Ok(tree) = root_tree(&mut self.helpers.objects, &commit)
        {
            return Ok(tree.oid);
        }
        let current = format!("{tip}^{{tree}}");
        self.git(&[OsStr::new("rev-parse"), current.as_ref()], None)
    }
}

fn tag_target(data: &[u8], hex_len: usize) -> Option<String> {
    let line = data.split(|b| *b == b'\n').next()?;
    let target = std::str::from_utf8(line).ok()?.strip_prefix("object ")?;
    (target.len() == hex_len && is_lower_hex(target.as_bytes())).then(|| target.to_owned())
}

fn is_reserved_journal_dir(path: &str) -> bool {
    let parts: Vec<&str> = path.split('/').collect();
    match parts.as_slice() {
        [events] => *events == layout::EVENTS,
        [events, replica] => *events == layout::EVENTS && is_replica_id(replica),
        [events, replica, claims] => {
            *events == layout::EVENTS && is_replica_id(replica) && *claims == layout::CLAIMS
        }
        _ => false,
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
