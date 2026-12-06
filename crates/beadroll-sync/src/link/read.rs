use std::ffi::OsStr;

use beadroll_core::text::strip;
use beadroll_git::{
    Object, Output, TreeListError, check_tree_entries, list_tree_with_subtrees, local_damage,
    root_tree,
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

    pub(super) fn listing(&mut self, tip: &str) -> Result<Vec<(Vec<u8>, String)>, Error> {
        if let Ok(commit) = self.helpers.objects.get(tip) {
            match list_tree_with_subtrees(&mut self.helpers.objects, &commit) {
                Ok(listing) => {
                    self.known.listed_trees(listing.subtrees);
                    return Ok(listing.files);
                }
                Err(TreeListError::UnsafeEntry) => return Err(self.unsafe_remote_tree()),
                Err(TreeListError::NoAnswer) => {}
            }
        }
        let args = ["ls-tree", "-r", "-t", "-z", tip].map(OsStr::new);
        let listing = self.run(&args)?;
        if !listing.success() {
            return Err(self.read_failed(tip, None, &args, &listing)?);
        }
        let root_spec = format!("{tip}:");
        let root_args = [
            OsStr::new("rev-parse"),
            "--verify".as_ref(),
            root_spec.as_ref(),
        ];
        let root = self.run(&root_args)?;
        if !root.success() {
            return Err(self.read_failed(tip, None, &root_args, &root)?);
        }
        self.verify_tree(tip, &root.stdout_text())?;
        let listing = listing.stdout;
        let mut rows = Vec::new();
        for row in listing.split(|b| *b == 0) {
            let Some(tab) = row.iter().position(|b| *b == b'\t') else {
                continue;
            };
            let meta = String::from_utf8_lossy(&row[..tab]);
            let mut fields = meta.split_whitespace();
            let kind = fields.nth(1);
            let Some(sha) = fields.next() else {
                continue;
            };
            if kind == Some("tree") {
                self.verify_tree(tip, sha)?;
                continue;
            }
            rows.push((row[tab + 1..].to_vec(), sha.to_owned()));
        }
        Ok(rows)
    }

    fn unsafe_remote_tree(&self) -> Error {
        let (shown_ref, url) = (&self.ref_name, self.url_text());
        Error::RemoteDamaged(format!(
            "{shown_ref} on {url} contains a malformed tree with an unsafe entry name; retrying \
             will not help. Every machine keeps its own journal: delete the ref there (`git \
             update-ref -d {shown_ref}` in that repository), then run `bead sync` on every machine \
             to publish again"
        ))
    }

    fn verify_tree(&mut self, tip: &str, sha: &str) -> Result<(), Error> {
        let object = match self.helpers.objects.get(sha) {
            Ok(object) => object,
            Err(_) => {
                let args = ["cat-file", "tree", sha].map(OsStr::new);
                let tree = self.run(&args)?;
                if !tree.success() {
                    return Err(self.read_failed(tip, None, &args, &tree)?);
                }
                Object {
                    oid: sha.to_owned(),
                    kind: "tree".to_owned(),
                    data: tree.stdout,
                }
            }
        };
        if object.kind != "tree" || object.oid != sha || !object.matches_name() {
            return Err(self.damage(&format!("tree {sha} does not hash to its name")));
        }
        if check_tree_entries(&object.data, sha.len() / 2).is_err() {
            return Err(self.unsafe_remote_tree());
        }
        Ok(())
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
