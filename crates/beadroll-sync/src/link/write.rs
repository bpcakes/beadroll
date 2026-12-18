use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::path::Path;

use beadroll_core::published::JournalPath;
use beadroll_core::text::strip;
use beadroll_git::{Hasher, IoError, ObjectFormat, Oid, Output, WriteError};
use beadroll_store::{
    FileKey, Memo, REMOTE_REF, claim_files, claim_keys, git_blob_oid_of_path, relative,
    segment_files,
};

use super::Link;
use crate::error::Error;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BlobUse {
    Comparison,
    Publication,
}

fn allow_fallback(error: WriteError) -> Result<(), Error> {
    match error {
        WriteError::Rejected | WriteError::BrokenSession => Ok(()),
        WriteError::Cancelled => Err(beadroll_store::Error::Cancelled.into()),
        WriteError::Timeout => Err(beadroll_store::Error::Timeout.into()),
    }
}

impl Link<'_> {
    pub(super) fn local_blobs(
        &mut self,
        for_tree: BlobUse,
    ) -> Result<BTreeMap<String, Oid>, Error> {
        let ws = self.ws;
        let segments = segment_files(ws)?;
        let attempts = claim_files(ws)?;
        let attempt_keys = claim_keys(ws, &attempts);
        let entries: Vec<(&Path, String, Option<FileKey>)> = segments
            .iter()
            .filter_map(|file| {
                let name = relative(ws, file);
                JournalPath::is_canonical_segment(&name)
                    .then(|| (file.as_path(), name, FileKey::of(file)))
            })
            .chain(
                attempts
                    .iter()
                    .zip(attempt_keys.iter().copied())
                    .filter_map(|(file, key)| {
                        let name = relative(ws, file);
                        JournalPath::is_canonical_attempt(&name).then_some((
                            file.as_path(),
                            name,
                            key,
                        ))
                    }),
            )
            .collect();
        let present: BTreeSet<&str> = entries.iter().map(|(_, name, _)| name.as_str()).collect();
        let memo = self.memo.get_or_insert_with(|| Memo::load(ws));
        memo.retain(|name| present.contains(name));
        let mut blobs = BTreeMap::new();
        let mut unknown = Vec::new();
        for (file, name, key) in entries {
            let remembered = key
                .as_ref()
                .and_then(|key| memo.blob(&name, key))
                .filter(|blob| {
                    for_tree == BlobUse::Comparison || self.known.contains_blob(&name, blob)
                });
            match remembered {
                Some(blob) => {
                    blobs.insert(name, blob.to_owned());
                }
                None => unknown.push((file, name, key)),
            }
        }
        if unknown.is_empty() {
            return Ok(blobs);
        }
        let paths: Vec<&Path> = unknown.iter().map(|(file, ..)| *file).collect();
        let shas = self.hash_files(&paths)?;
        for ((_, name, key), sha) in unknown.into_iter().zip(shas) {
            self.hashed.push(name.clone());
            if let Some(key) = key {
                self.memo().hashed(&name, key, &sha);
            }
            self.known.made_blob(sha.clone());
            blobs.insert(name, sha);
        }
        Ok(blobs)
    }

    pub(crate) fn local_board_blobs(
        &mut self,
        for_tree: BlobUse,
        object_format: ObjectFormat,
    ) -> Result<BTreeMap<String, (Oid, u64)>, Error> {
        let ws = self.ws;
        let segments = segment_files(ws)?;
        let entries: Vec<(&Path, String, Option<FileKey>)> = segments
            .iter()
            .filter_map(|file| {
                let name = relative(ws, file);
                JournalPath::is_canonical_segment(&name)
                    .then(|| (file.as_path(), name, FileKey::of(file)))
            })
            .collect();
        let present: BTreeSet<&str> = entries.iter().map(|(_, name, _)| name.as_str()).collect();
        let memo = self.memo.get_or_insert_with(|| Memo::load(ws));
        memo.retain(|name| present.contains(name));
        let mut blobs = BTreeMap::new();
        let mut unknown = Vec::new();
        for (file, name, key) in entries {
            let remembered = key.as_ref().and_then(|key| {
                let blob = memo.blob(&name, key)?;
                (for_tree == BlobUse::Comparison || self.known.contains_blob(&name, blob))
                    .then(|| (blob.to_owned(), key.byte_len()))
            });
            match remembered {
                Some(entry) => {
                    blobs.insert(name, entry);
                }
                None => unknown.push((file, name, key)),
            }
        }
        if unknown.is_empty() {
            return Ok(blobs);
        }
        if for_tree == BlobUse::Comparison {
            for (file, name, key) in unknown {
                let (len, sha) = git_blob_oid_of_path(object_format, file)?;
                if let Some(key) = key.filter(|key| key.byte_len() == len) {
                    self.memo().hashed(&name, key, &sha);
                }
                blobs.insert(name, (sha, len));
            }
            return Ok(blobs);
        }
        let paths: Vec<&Path> = unknown.iter().map(|(file, ..)| *file).collect();
        let shas = self.hash_files(&paths)?;
        for ((file, name, _), sha) in unknown.into_iter().zip(shas) {
            let key = FileKey::of(file);
            let len = match key {
                Some(key) => {
                    self.memo().hashed(&name, key, &sha);
                    key.byte_len()
                }
                None => std::fs::metadata(file)
                    .map_err(|err| IoError::at(&err, file))?
                    .len(),
            };
            self.hashed.push(name.clone());
            self.known.made_blob(sha.clone());
            blobs.insert(name, (sha, len));
        }
        Ok(blobs)
    }

    fn hash_files(&mut self, paths: &[&Path]) -> Result<Vec<Oid>, Error> {
        match self.helpers.hasher.hash(paths) {
            Ok(shas) => Ok(shas),
            Err(WriteError::Rejected) => paths
                .iter()
                .map(|path| {
                    self.git_oid(
                        &[
                            OsStr::new("hash-object"),
                            "-w".as_ref(),
                            "--no-filters".as_ref(),
                            "--".as_ref(),
                            path.as_os_str(),
                        ],
                        None,
                    )
                })
                .collect(),
            Err(error) => {
                allow_fallback(error)?;
                let args = ["hash-object", "-w", "--no-filters", "--stdin-paths"].map(OsStr::new);
                let printed = self.git(&args, Some(Hasher::path_lines(paths)))?;
                parse_hashes(&printed, paths.len())
            }
        }
    }

    pub(super) fn blob_of(&mut self, data: Vec<u8>) -> Result<Oid, Error> {
        match self.helpers.hasher.hash_data(&data) {
            Ok(sha) => Ok(sha),
            Err(error) => {
                allow_fallback(error)?;
                let args = ["hash-object", "-w", "--stdin"].map(OsStr::new);
                self.git_oid(&args, Some(data))
            }
        }
    }

    pub(super) fn make_tree(&mut self, entries: String) -> Result<Oid, Error> {
        match self.helpers.trees.make(entries.as_bytes()) {
            Ok(tree) => Ok(tree),
            Err(WriteError::Rejected) => Err(Error::GitError("invalid mktree input".into())),
            Err(error) => {
                allow_fallback(error)?;
                self.git_oid(&[OsStr::new("mktree")], Some(entries.into_bytes()))
            }
        }
    }

    pub(super) fn make_tree_z(&mut self, entries: Vec<u8>) -> Result<Oid, Error> {
        match self.helpers.raw_trees.make(&entries) {
            Ok(tree) => Ok(tree),
            Err(WriteError::Rejected) => Err(Error::GitError("invalid mktree -z input".into())),
            Err(error) => {
                allow_fallback(error)?;
                self.git_oid(&[OsStr::new("mktree"), OsStr::new("-z")], Some(entries))
            }
        }
    }

    pub(super) fn keep_fetched(&mut self, tip: &Oid, mine: &str) -> Result<(), Error> {
        match self.helpers.refs.apply(&[
            format!("update {REMOTE_REF} {tip}"),
            format!("delete {mine}"),
        ]) {
            Ok(()) => return Ok(()),
            Err(error) => allow_fallback(error)?,
        }
        let update_args = [OsStr::new("update-ref"), REMOTE_REF.as_ref(), tip.as_ref()];
        let updated = self.run(&update_args)?;
        if self.format() == super::JournalFormat::Board && !updated.success() {
            return Err(self.classify_board_ref_update_error(Some(tip), &update_args, &updated)?);
        }
        let delete_args = [OsStr::new("update-ref"), "-d".as_ref(), mine.as_ref()];
        let deleted = self.run(&delete_args)?;
        if self.format() == super::JournalFormat::Board && !deleted.success() {
            return Err(self.classify_board_ref_update_error(None, &delete_args, &deleted)?);
        }
        Ok(())
    }

    fn classify_board_ref_update_error(
        &self,
        tip: Option<&Oid>,
        args: &[&OsStr],
        out: &Output,
    ) -> Result<Error, Error> {
        if !out.killed() {
            let said = String::from_utf8_lossy(&out.stderr);
            let said = strip(&said);
            if super::board::is_board_local_fs_error(&self.git_dir, said) {
                return Ok(out.failed(args).into());
            }
            if self.is_local_damage(said)
                || said.contains("cannot lock ref")
                || said.contains("reference broken")
                || said.contains("unable to resolve reference")
                || said.contains("File exists")
                || said.contains("packed-refs")
            {
                return Ok(self.damage(said));
            }
            if let Some(tip) = tip
                && let Some(lost) = self.lost(tip, Some(tip.as_str()), out)?
            {
                return Ok(self.damage(&lost));
            }
        }
        Ok(out.failed(args).into())
    }

    pub(crate) fn keep_published(&mut self, commit: &Oid) -> Result<(), Error> {
        match self
            .helpers
            .refs
            .apply(&[format!("update {REMOTE_REF} {commit}")])
        {
            Ok(()) => return Ok(()),
            Err(error) => allow_fallback(error)?,
        }
        match self.run(&[
            OsStr::new("update-ref"),
            REMOTE_REF.as_ref(),
            commit.as_ref(),
        ]) {
            Err(error) if error.interrupted() => Err(error),
            _ => Ok(()),
        }
    }

    pub(crate) fn keep_published_board(&mut self, commit: &Oid) -> Result<(), Error> {
        match self
            .helpers
            .refs
            .apply(&[format!("update {REMOTE_REF} {commit}")])
        {
            Ok(()) => return Ok(()),
            Err(error) => allow_fallback(error)?,
        }
        let args = [
            OsStr::new("update-ref"),
            REMOTE_REF.as_ref(),
            commit.as_ref(),
        ];
        let out = self.run(&args)?;
        if out.success() {
            Ok(())
        } else {
            Err(out.failed(&args).into())
        }
    }
}

fn parse_hashes(printed: &str, paths: usize) -> Result<Vec<Oid>, Error> {
    let names = printed
        .lines()
        .map(Link::parse_oid)
        .collect::<Result<Vec<_>, _>>()?;
    if names.len() != paths {
        return Err(Error::GitError(
            "git returned the wrong number of object IDs".into(),
        ));
    }
    Ok(names)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fallback_hashes_require_one_full_object_id_per_path() {
        let first = "a".repeat(40);
        let last = "2".repeat(40);
        let printed = format!("{first}\n{last}\n");
        assert_eq!(
            parse_hashes(&printed, 2).unwrap(),
            [Oid::parse(&first).unwrap(), Oid::parse(&last).unwrap()]
        );
        for (answer, count) in [
            ("", 1),
            (&printed, 1),
            (&printed, 3),
            (&format!("{first}\nHEAD"), 2),
            (&format!("{}\n{last}", first.to_uppercase()), 2),
        ] {
            assert!(
                matches!(parse_hashes(answer, count), Err(Error::GitError(_))),
                "{answer:?}"
            );
        }
    }
}
