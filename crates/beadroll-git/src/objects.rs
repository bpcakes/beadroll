mod header;
mod walk;

use crate::{ObjectFormat, Oid};
pub use header::{ObjectHeader, ObjectKind};

#[cfg(test)]
use crate::hash::hex;
use crate::hash::{ObjectHasher, object_id};
use crate::session::{Process, SessionError, git_client};

pub use walk::{
    MAX_TREE_DEPTH, MAX_TREE_ENTRIES, MAX_TREE_PATH_BYTES, MAX_TREE_RAW_BYTES, REGULAR_BLOB,
    RootEntry, TreeEntry, TreeListing, WalkError, list_tree_with_subtrees, tree_mode_to_mktree,
    walk_tree_with_subtrees,
};
#[cfg(test)]
use walk::{TreeWalkLimits, list_tree, parse_tree_entries, walk_tree_with_limits};

pub const MAX_TAG_DEPTH: usize = 16;
pub const MAX_PEEL_OBJECT_BYTES: usize = 4 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerifiedObject {
    pub matches: bool,
    pub kind: ObjectKind,
    pub first_line: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Object {
    pub oid: Oid,
    pub kind: ObjectKind,
    pub data: Vec<u8>,
}

impl Object {
    pub fn matches_name(&self) -> bool {
        object_id(self.kind, &self.data, self.oid.format()) == self.oid
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ReadError {
    #[error("the git object is missing")]
    Missing,
    #[error("the object name is invalid or ambiguous")]
    Rejected,
    #[error("the git object reader could not start or gave an invalid reply")]
    BrokenSession,
    #[error("operation deadline expired")]
    Timeout,
    #[error("operation cancelled")]
    Cancelled,
}

impl From<SessionError> for ReadError {
    fn from(error: SessionError) -> Self {
        match error {
            SessionError::Broken => Self::BrokenSession,
            SessionError::Timeout => Self::Timeout,
            SessionError::Cancelled => Self::Cancelled,
        }
    }
}

git_client!(Objects, "cat-file", "--batch-command");

impl Objects {
    pub fn name(&mut self, name: &str) -> Result<Oid, ReadError> {
        self.ask("info", name, |_, header| Ok(header.oid))
    }

    pub fn header(&mut self, name: &str) -> Result<ObjectHeader, ReadError> {
        self.ask("info", name, |_, header| Ok(header))
    }

    pub fn get(&mut self, name: &str) -> Result<Object, ReadError> {
        self.ask("contents", name, contents)
    }

    pub fn get_bounded(
        &mut self,
        name: &Oid,
        max_bytes: usize,
    ) -> Result<Object, WalkError<ReadError>> {
        let object = self
            .ask("contents", name.as_str(), |process, header| {
                if header.exceeds(max_bytes) {
                    return Ok(None);
                }
                contents(process, header).map(Some)
            })
            .map_err(WalkError::Read)?;
        match object {
            Some(object) => Ok(object),
            None => {
                // The rejected body is still in the pipe.
                self.stop();
                Err(WalkError::TooLarge)
            }
        }
    }

    pub fn verify_object_hash(&mut self, expected: &Oid) -> Result<VerifiedObject, ReadError> {
        self.ask("contents", expected.as_str(), |process, header| {
            let size = header.size.ok_or(SessionError::Broken)?;
            let mut hasher = ObjectHasher::new(header.kind, size, expected.format());
            let mut first_line = Vec::new();
            let mut saw_newline = false;
            process.stream_exact(size, |chunk| {
                hasher.update(chunk);
                if !saw_newline && first_line.len() < 128 {
                    let take = match chunk.iter().position(|&b| b == b'\n') {
                        Some(pos) => {
                            saw_newline = true;
                            pos
                        }
                        None => chunk.len(),
                    };
                    let room = 128 - first_line.len();
                    first_line.extend_from_slice(&chunk[..take.min(room)]);
                }
            })?;
            if process.exact(1)? != b"\n" {
                return Err(SessionError::Broken);
            }
            Ok(VerifiedObject {
                matches: header.oid == *expected && hasher.finish() == *expected,
                kind: header.kind,
                first_line,
            })
        })
    }

    fn ask<T>(
        &mut self,
        command: &str,
        name: &str,
        read: impl FnOnce(&mut Process, ObjectHeader) -> Result<T, SessionError>,
    ) -> Result<T, ReadError> {
        self.session.check()?;
        if name.is_empty() || name.contains(['\n', '\r', '\0']) {
            return Err(ReadError::Rejected);
        }
        self.session.request(|process| {
            process.send(format!("{command} {name}\n").as_bytes())?;
            let line = process.line()?;
            let header = std::str::from_utf8(&line).map_err(|_| SessionError::Broken)?;
            match header.strip_prefix(name) {
                Some(" missing") => return Ok(Err(ReadError::Missing)),
                Some(" ambiguous") => return Ok(Err(ReadError::Rejected)),
                _ => {}
            }
            read(
                process,
                ObjectHeader::parse(header).ok_or(SessionError::Broken)?,
            )
            .map(Ok)
        })?
    }
}

fn contents(process: &mut Process, header: ObjectHeader) -> Result<Object, SessionError> {
    let data = process.exact(header.size.ok_or(SessionError::Broken)?)?;
    if process.exact(1)? != b"\n" {
        return Err(SessionError::Broken);
    }
    Ok(Object {
        oid: header.oid,
        kind: header.kind,
        data,
    })
}

pub fn batch_answers(mut out: &[u8], count: usize) -> Vec<Option<Object>> {
    let mut answers = Vec::with_capacity(count);
    let mut readable = true;
    for _ in 0..count {
        let mut read = || -> Option<Option<Object>> {
            let at = out.iter().position(|b| *b == b'\n')?;
            let (header, rest) = (out.get(..at)?, out.get(at + 1..)?);
            out = rest;
            let header = std::str::from_utf8(header).ok()?;
            if header.ends_with(" missing") {
                return Some(None);
            }
            let header = ObjectHeader::parse(header)?;
            let size = header.size.and_then(|size| usize::try_from(size).ok())?;
            let data = out.get(..size)?.to_vec();
            if out.get(size) != Some(&b'\n') {
                return None;
            }
            out = out.get(size + 1..)?;
            Some(Some(Object {
                oid: header.oid,
                kind: header.kind,
                data,
            }))
        };
        match readable.then(&mut read).flatten() {
            Some(answer) => answers.push(answer),
            None => {
                readable = false;
                answers.push(None);
            }
        }
    }
    answers
}

pub fn peel_commit<E>(
    tip: &Oid,
    read_object: impl FnMut(&Oid, usize) -> Result<Object, WalkError<E>>,
) -> Result<Object, WalkError<E>> {
    peel_commit_with_limit(tip, MAX_PEEL_OBJECT_BYTES, read_object)
}

pub(crate) fn peel_commit_with_limit<E>(
    tip: &Oid,
    max_bytes: usize,
    mut read_object: impl FnMut(&Oid, usize) -> Result<Object, WalkError<E>>,
) -> Result<Object, WalkError<E>> {
    let mut current = tip.to_owned();
    for _ in 0..=MAX_TAG_DEPTH {
        let object = checked_object(&current, max_bytes, &mut read_object)?;
        match object.kind {
            ObjectKind::Commit => return Ok(object),
            ObjectKind::Tag => {
                current =
                    tag_target(&object.data, object.oid.format()).ok_or(WalkError::MalformedTag)?;
            }
            kind @ (ObjectKind::Tree | ObjectKind::Blob) => {
                return Err(WalkError::NotCommit { kind });
            }
        }
    }
    Err(WalkError::TooManyTags)
}

pub fn peel_root_tree<E>(
    tip: &Oid,
    read_object: impl FnMut(&Oid, usize) -> Result<Object, WalkError<E>>,
) -> Result<Object, WalkError<E>> {
    read_root(tip, MAX_PEEL_OBJECT_BYTES, MAX_TREE_RAW_BYTES, read_object)
}

fn checked_object<E>(
    oid: &Oid,
    limit: usize,
    read_object: impl FnOnce(&Oid, usize) -> Result<Object, WalkError<E>>,
) -> Result<Object, WalkError<E>> {
    let object = read_object(oid, limit)?;
    if object.data.len() > limit {
        return Err(WalkError::TooLarge);
    }
    if &object.oid != oid || !object.matches_name() {
        return Err(WalkError::Mismatched {
            kind: object.kind,
            oid: oid.clone(),
        });
    }
    Ok(object)
}

fn read_root<E>(
    tip: &Oid,
    max_peel_bytes: usize,
    max_tree_bytes: usize,
    mut read_object: impl FnMut(&Oid, usize) -> Result<Object, WalkError<E>>,
) -> Result<Object, WalkError<E>> {
    let commit = peel_commit_with_limit(tip, max_peel_bytes, &mut read_object)?;
    let tree_oid =
        commit_tree(&commit.data, commit.oid.format()).ok_or(WalkError::MalformedCommit)?;
    let tree = checked_object(&tree_oid, max_tree_bytes, read_object)?;
    if tree.kind != ObjectKind::Tree {
        return Err(WalkError::NotTree {
            kind: tree.kind,
            oid: tree_oid,
        });
    }
    Ok(tree)
}

pub(crate) fn root_tree_bounded(
    objects: &mut Objects,
    tip: &Oid,
    max_bytes: usize,
) -> Result<Object, WalkError<ReadError>> {
    root_tree_with_limits(objects, tip, MAX_PEEL_OBJECT_BYTES, max_bytes)
}

pub(crate) fn root_tree_with_limits(
    objects: &mut Objects,
    tip: &Oid,
    max_peel_bytes: usize,
    max_tree_bytes: usize,
) -> Result<Object, WalkError<ReadError>> {
    read_root(tip, max_peel_bytes, max_tree_bytes, |oid, limit| {
        objects.get_bounded(oid, limit)
    })
}

pub fn root_tree(objects: &mut Objects, tip: &Oid) -> Result<Object, WalkError<ReadError>> {
    root_tree_bounded(objects, tip, MAX_TREE_RAW_BYTES)
}

fn tag_target(data: &[u8], format: ObjectFormat) -> Option<Oid> {
    let line = data.split(|b| *b == b'\n').next()?;
    let target = std::str::from_utf8(line).ok()?.strip_prefix("object ")?;
    Oid::parse(target).filter(|oid| oid.format() == format)
}

pub fn commit_tree(data: &[u8], format: ObjectFormat) -> Option<Oid> {
    let tree_len = format.hex_len() + 5;
    if data.len() <= tree_len + 1 || !data.starts_with(b"tree ") || data[tree_len] != b'\n' {
        return None;
    }
    let tree = Oid::parse(std::str::from_utf8(&data[5..tree_len]).ok()?)?;
    let parent_len = format.hex_len() + 7;
    let mut rest = &data[tree_len + 1..];
    while rest.len() > parent_len && rest.starts_with(b"parent ") {
        if rest.len() <= parent_len + 1 || rest[parent_len] != b'\n' {
            return None;
        }
        let parent = &rest[7..parent_len];
        if !Oid::is_hex(parent) || parent == tree.as_str().as_bytes() {
            return None;
        }
        rest = &rest[parent_len + 1..];
    }
    Some(tree)
}

#[cfg(test)]
mod tests;
