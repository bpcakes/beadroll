use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

use beadroll_core::published::JournalPath;
use beadroll_git::WriteError;
use beadroll_store::{FileKey, Memo, REMOTE_REF, claim_files, claim_keys, relative, segment_files};

use super::Link;
use crate::error::Error;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BlobUse {
    Comparison,
    Publication,
}

impl Link<'_> {
    pub(super) fn local_blobs(
        &mut self,
        for_tree: BlobUse,
    ) -> Result<BTreeMap<String, String>, Error> {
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

    fn hash_files(&mut self, paths: &[&Path]) -> Result<Vec<String>, Error> {
        match self.helpers.hasher.hash(paths) {
            Ok(shas) => Ok(shas),
            Err(WriteError::Rejected) => paths
                .iter()
                .map(|path| {
                    self.git(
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
            Err(WriteError::BrokenSession) => {
                let mut input = Vec::new();
                for path in paths {
                    input.extend_from_slice(path.as_os_str().as_bytes());
                    input.push(b'\n');
                }
                let args = ["hash-object", "-w", "--no-filters", "--stdin-paths"].map(OsStr::new);
                let printed = self.git(&args, Some(input))?;
                Ok(printed.split_whitespace().map(str::to_owned).collect())
            }
        }
    }

    pub(super) fn blob_of(&mut self, data: Vec<u8>) -> Result<String, Error> {
        match self.helpers.hasher.hash_data(&data) {
            Ok(sha) => Ok(sha),
            Err(WriteError::Rejected | WriteError::BrokenSession) => {
                let args = ["hash-object", "-w", "--stdin"].map(OsStr::new);
                self.git(&args, Some(data))
            }
        }
    }

    pub(super) fn make_tree(&mut self, entries: String) -> Result<String, Error> {
        match self.helpers.trees.make(entries.as_bytes()) {
            Ok(tree) => Ok(tree),
            Err(WriteError::Rejected) => Err(Error::GitError("invalid mktree input".into())),
            Err(WriteError::BrokenSession) => {
                self.git(&[OsStr::new("mktree")], Some(entries.into_bytes()))
            }
        }
    }

    pub(super) fn keep_fetched(&mut self, tip: &str, mine: &str) -> Result<(), Error> {
        if self
            .helpers
            .refs
            .apply(&[
                format!("update {REMOTE_REF} {tip}"),
                format!("delete {mine}"),
            ])
            .is_ok()
        {
            return Ok(());
        }
        self.run(&[OsStr::new("update-ref"), REMOTE_REF.as_ref(), tip.as_ref()])?;
        self.run(&[OsStr::new("update-ref"), "-d".as_ref(), mine.as_ref()])?;
        Ok(())
    }

    pub(super) fn keep_published(&mut self, commit: &str) {
        if self
            .helpers
            .refs
            .apply(&[format!("update {REMOTE_REF} {commit}")])
            .is_ok()
        {
            return;
        }
        let _ = self.run(&[
            OsStr::new("update-ref"),
            REMOTE_REF.as_ref(),
            commit.as_ref(),
        ]);
    }
}
