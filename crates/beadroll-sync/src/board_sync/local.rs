use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use beadroll_git::{ObjectFormat, Oid};
use beadroll_store::{
    FileKey, Memo, Workspace, board_segment_files, git_blob_oid_of_path, relative,
};

use crate::error::Error;

/// The content and the length of each of the store's segments.
pub(crate) type LocalSegments = BTreeMap<String, (Oid, u64)>;

pub(crate) struct Unhashed {
    pub(crate) file: PathBuf,
    pub(crate) name: String,
    pub(crate) key: Option<FileKey>,
}

/// The segments whose content the memo still knows and that are `usable`, and the others.
pub(crate) fn remembered_segments(
    ws: &Workspace,
    memo: &mut Memo,
    usable: impl Fn(&str, &Oid) -> bool,
) -> Result<(LocalSegments, Vec<Unhashed>), Error> {
    let entries: Vec<Unhashed> = board_segment_files(ws)?
        .into_iter()
        .map(|file| Unhashed {
            name: relative(ws, &file),
            key: FileKey::of(&file),
            file,
        })
        .collect();
    let present: BTreeSet<&str> = entries.iter().map(|entry| entry.name.as_str()).collect();
    memo.retain(|name| present.contains(name));
    let mut segments = LocalSegments::new();
    let mut unhashed = Vec::new();
    for entry in entries {
        let remembered = entry.key.as_ref().and_then(|key| {
            let content = memo.blob(&entry.name, key)?;
            usable(&entry.name, content).then(|| (content.to_owned(), key.byte_len()))
        });
        match remembered {
            Some(content) => {
                segments.insert(entry.name, content);
            }
            None => unhashed.push(entry),
        }
    }
    Ok((segments, unhashed))
}

pub(crate) fn local_segments(
    ws: &Workspace,
    memo: &mut Memo,
    object_format: ObjectFormat,
) -> Result<LocalSegments, Error> {
    let (mut segments, unhashed) = remembered_segments(ws, memo, |_, _| true)?;
    for Unhashed { file, name, key } in unhashed {
        let (len, content) = git_blob_oid_of_path(object_format, &file)?;
        if let Some(key) = key.filter(|key| key.byte_len() == len) {
            memo.hashed(&name, key, &content);
        }
        segments.insert(name, (content, len));
    }
    Ok(segments)
}
