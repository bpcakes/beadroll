mod walk;

#[cfg(test)]
use crate::hash::hex;
use crate::hash::object_id;
use crate::runner::Env;
use crate::session::{NoAnswer, Session};

pub use walk::{
    MAX_TREE_DEPTH, MAX_TREE_ENTRIES, MAX_TREE_PATH_BYTES, REGULAR_BLOB, TreeEntry, TreeListing,
    WalkError, list_tree, list_tree_with_subtrees, walk_tree_with_subtrees,
};
#[cfg(test)]
use walk::{TreeWalkLimits, parse_tree_entries, walk_tree_with_limits};

pub const MAX_TAG_DEPTH: usize = 16;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Object {
    pub oid: String,
    pub kind: String,
    pub data: Vec<u8>,
}

impl Object {
    pub fn matches_name(&self) -> bool {
        object_id(&self.kind, &self.data, self.oid.len()).as_deref() == Some(self.oid.as_str())
    }
}

#[derive(Debug)]
pub struct Objects {
    env: Env,
    session: Option<Session>,
}

impl Objects {
    pub fn new(env: &Env) -> Objects {
        Objects {
            env: env.clone(),
            session: None,
        }
    }

    pub fn start(&mut self) {
        if self.session.is_none() {
            self.session = Session::start(&self.env, ["cat-file", "--batch-command"]).ok();
        }
    }

    pub fn stop(&mut self) {
        self.session = None;
    }

    pub fn name(&mut self, name: &str) -> Result<String, NoAnswer> {
        self.ask("info", name).map(|object| object.oid)
    }

    pub fn get(&mut self, name: &str) -> Result<Object, NoAnswer> {
        self.ask("contents", name)
    }

    fn ask(&mut self, command: &str, name: &str) -> Result<Object, NoAnswer> {
        if name.is_empty() || name.contains(['\n', '\r']) {
            return Err(NoAnswer);
        }
        let session = match &mut self.session {
            Some(session) => session,
            slot @ None => slot.insert(Session::start(&self.env, ["cat-file", "--batch-command"])?),
        };
        match ask(session, command, name) {
            Ok(Some(object)) => Ok(object),
            Ok(None) => Err(NoAnswer),
            Err(NoAnswer) => {
                self.session = None;
                Err(NoAnswer)
            }
        }
    }
}

fn ask(session: &mut Session, command: &str, name: &str) -> Result<Option<Object>, NoAnswer> {
    session.send(format!("{command} {name}\n").as_bytes())?;
    let header = String::from_utf8(session.line()?).map_err(|_| NoAnswer)?;
    if let Some(said) = header.strip_prefix(name)
        && matches!(said, " missing" | " ambiguous")
    {
        return Ok(None);
    }
    let header = header_fields(&header).ok_or(NoAnswer)?;
    let mut data = Vec::new();
    if command == "contents" {
        data = session.exact(u64::try_from(header.size).map_err(|_| NoAnswer)?)?;
        if session.exact(1)? != b"\n" {
            return Err(NoAnswer);
        }
    }
    Ok(Some(Object {
        oid: header.oid.to_owned(),
        kind: header.kind.to_owned(),
        data,
    }))
}

struct Header<'a> {
    oid: &'a str,
    kind: &'a str,
    size: usize,
}

fn header_fields(header: &str) -> Option<Header<'_>> {
    let fields: Vec<&str> = header.split(' ').collect();
    let [oid, kind, size] = fields.as_slice() else {
        return None;
    };
    let known = matches!(*kind, "blob" | "tree" | "commit" | "tag");
    if !known || !is_object_name(oid.as_bytes()) || !digits(size) {
        return None;
    }
    Some(Header {
        oid,
        kind,
        size: size.parse().ok()?,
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
            let header = header_fields(header)?;
            let data = out.get(..header.size)?.to_vec();
            if out.get(header.size) != Some(&b'\n') {
                return None;
            }
            out = out.get(header.size + 1..)?;
            Some(Some(Object {
                oid: header.oid.to_owned(),
                kind: header.kind.to_owned(),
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
    tip: &str,
    mut read_object: impl FnMut(&str) -> Result<Object, E>,
) -> Result<Object, WalkError<E>> {
    let mut current = tip.to_owned();
    for _ in 0..MAX_TAG_DEPTH {
        let object = read_object(&current).map_err(WalkError::Read)?;
        if object.oid != current || !object.matches_name() {
            return Err(WalkError::Mismatched {
                kind: object.kind,
                oid: current,
            });
        }
        match object.kind.as_str() {
            "commit" => return Ok(object),
            "tag" => {
                current =
                    tag_target(&object.data, object.oid.len()).ok_or(WalkError::MalformedTag)?;
            }
            other => {
                return Err(WalkError::NotCommit {
                    kind: other.to_owned(),
                });
            }
        }
    }
    Err(WalkError::TooManyTags)
}

pub fn peel_root_tree<E>(
    tip: &str,
    mut read_object: impl FnMut(&str) -> Result<Object, E>,
) -> Result<Object, WalkError<E>> {
    let commit = peel_commit(tip, &mut read_object)?;
    let tree_oid = commit_tree(&commit.data, commit.oid.len()).ok_or(WalkError::MalformedCommit)?;
    let tree = read_object(&tree_oid).map_err(WalkError::Read)?;
    if tree.oid != tree_oid || !tree.matches_name() {
        return Err(WalkError::Mismatched {
            kind: tree.kind,
            oid: tree_oid,
        });
    }
    if tree.kind != "tree" {
        return Err(WalkError::NotTree {
            kind: tree.kind,
            oid: tree_oid,
        });
    }
    Ok(tree)
}

pub fn root_tree(objects: &mut Objects, tip: &str) -> Result<Object, WalkError<NoAnswer>> {
    peel_root_tree(tip, |oid| objects.get(oid))
}

fn tag_target(data: &[u8], hex_len: usize) -> Option<String> {
    let line = data.split(|b| *b == b'\n').next()?;
    let target = std::str::from_utf8(line).ok()?.strip_prefix("object ")?;
    (target.len() == hex_len && lower_hex(target)).then(|| target.to_owned())
}

pub fn commit_tree(data: &[u8], hex_len: usize) -> Option<String> {
    let tree_len = hex_len + 5;
    if data.len() <= tree_len + 1 || !data.starts_with(b"tree ") || data[tree_len] != b'\n' {
        return None;
    }
    let tree = std::str::from_utf8(&data[5..tree_len]).ok()?;
    if !lower_hex(tree) {
        return None;
    }
    let parent_len = hex_len + 7;
    let mut rest = &data[tree_len + 1..];
    while rest.len() > parent_len && rest.starts_with(b"parent ") {
        if rest.len() <= parent_len + 1 || rest[parent_len] != b'\n' {
            return None;
        }
        let parent = std::str::from_utf8(&rest[7..parent_len]).ok()?;
        if !lower_hex(parent) || parent == tree {
            return None;
        }
        rest = &rest[parent_len + 1..];
    }
    Some(tree.to_owned())
}

pub fn is_object_name(name: &[u8]) -> bool {
    matches!(name.len(), 40 | 64) && name.iter().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn lower_hex(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn digits(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit())
}

#[cfg(test)]
mod tests;
