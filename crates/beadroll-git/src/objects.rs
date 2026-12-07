use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use crate::hash::{hex, object_id};
use crate::runner::Env;
use crate::session::{NoAnswer, Session};

pub const MAX_TREE_DEPTH: usize = 2048;
pub const REGULAR_BLOB: u32 = 0o100644;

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

pub fn root_tree(objects: &mut Objects, commit: &Object) -> Result<Object, NoAnswer> {
    let hex_len = commit.oid.len();
    if commit.kind != "commit" || !commit.matches_name() {
        return Err(NoAnswer);
    }
    let tree_oid = commit_tree(&commit.data, hex_len).ok_or(NoAnswer)?;
    let tree = objects.get(&tree_oid)?;
    if tree.kind != "tree" || tree.oid != tree_oid || !tree.matches_name() {
        return Err(NoAnswer);
    }
    Ok(tree)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TreeEntry {
    pub mode: u32,
    pub path: Vec<u8>,
    pub oid: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TreeListError {
    NoAnswer,
    UnsafeEntry,
    TooDeep,
}

impl From<NoAnswer> for TreeListError {
    fn from(_: NoAnswer) -> Self {
        TreeListError::NoAnswer
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WalkError<E> {
    Read(E),
    Malformed,
    Mismatched { oid: String },
    UnsafeEntry,
    TooDeep,
}

pub fn list_tree(
    objects: &mut Objects,
    commit: &Object,
) -> Result<Vec<(Vec<u8>, String)>, TreeListError> {
    Ok(list_tree_with_subtrees(objects, commit)?
        .files
        .into_iter()
        .map(|entry| (entry.path, entry.oid))
        .collect())
}

#[derive(Debug)]
pub struct TreeListing {
    pub files: Vec<TreeEntry>,
    pub subtrees: HashMap<Vec<u8>, String>,
    pub non_canonical: bool,
}

pub fn list_tree_with_subtrees(
    objects: &mut Objects,
    commit: &Object,
) -> Result<TreeListing, TreeListError> {
    let root = root_tree(objects, commit)?;
    walk_tree_with_subtrees(&root, |oid| objects.get(oid)).map_err(|error| match error {
        WalkError::UnsafeEntry => TreeListError::UnsafeEntry,
        WalkError::TooDeep => TreeListError::TooDeep,
        WalkError::Read(_) | WalkError::Malformed | WalkError::Mismatched { .. } => {
            TreeListError::NoAnswer
        }
    })
}

pub fn walk_tree_with_subtrees<E>(
    root: &Object,
    read_tree: impl FnMut(&str) -> Result<Object, E>,
) -> Result<TreeListing, WalkError<E>> {
    walk_tree_with_limit(root, MAX_TREE_DEPTH, read_tree)
}

fn walk_tree_with_limit<E>(
    root: &Object,
    max_depth: usize,
    read_tree: impl FnMut(&str) -> Result<Object, E>,
) -> Result<TreeListing, WalkError<E>> {
    if root.kind != "tree" || !root.matches_name() {
        return Err(WalkError::Mismatched {
            oid: root.oid.clone(),
        });
    }
    let mut listing = Listing {
        read_tree,
        raw_len: root.oid.len() / 2,
        trees: HashMap::new(),
        rows: Vec::new(),
        subtrees: HashMap::new(),
        non_canonical: false,
    };
    listing.walk(Rc::new(root.data.clone()), max_depth)?;
    Ok(TreeListing {
        files: listing.rows,
        subtrees: listing.subtrees,
        non_canonical: listing.non_canonical,
    })
}

struct Frame {
    prefix: Vec<u8>,
    data: Rc<Vec<u8>>,
    offset: usize,
}

struct Listing<F> {
    read_tree: F,
    raw_len: usize,
    trees: HashMap<String, Rc<Vec<u8>>>,
    rows: Vec<TreeEntry>,
    subtrees: HashMap<Vec<u8>, String>,
    non_canonical: bool,
}

impl<E, F: FnMut(&str) -> Result<Object, E>> Listing<F> {
    fn validate_entries(&mut self, data: &[u8]) -> Result<(), WalkError<E>> {
        let entries = match parse_tree_entries(data, self.raw_len) {
            Ok(entries) => entries,
            Err(TreeListError::UnsafeEntry) => return Err(WalkError::UnsafeEntry),
            Err(TreeListError::NoAnswer | TreeListError::TooDeep) => {
                return Err(WalkError::Malformed);
            }
        };
        let mut seen = HashSet::with_capacity(entries.len());
        let mut previous: Option<&Entry<'_>> = None;
        for entry in &entries {
            if entry.mode > 0o177777 {
                return Err(WalkError::Malformed);
            }
            if entry.zero_padded
                || !seen.insert(entry.name)
                || previous
                    .is_some_and(|prev| git_entry_cmp(prev, entry) != std::cmp::Ordering::Less)
            {
                self.non_canonical = true;
            }
            previous = Some(entry);
        }
        Ok(())
    }

    fn walk(&mut self, root_data: Rc<Vec<u8>>, max_depth: usize) -> Result<(), WalkError<E>> {
        self.validate_entries(&root_data)?;
        let mut stack = vec![Frame {
            prefix: Vec::new(),
            data: root_data,
            offset: 0,
        }];
        while let Some(frame) = stack.last_mut() {
            let Some(entry) = next_entry(&frame.data, &mut frame.offset, self.raw_len) else {
                stack.pop();
                continue;
            };
            let mode = entry.mode;
            let oid = hex(entry.oid);
            let mut path = frame.prefix.clone();
            path.extend_from_slice(entry.name);
            if mode & 0o170000 != 0o040000 {
                self.rows.push(TreeEntry { mode, path, oid });
                continue;
            }
            if mode != 0o040000 {
                self.non_canonical = true;
            }
            if stack.len() > max_depth {
                return Err(WalkError::TooDeep);
            }
            if self.subtrees.insert(path.clone(), oid.clone()).is_some() {
                self.non_canonical = true;
            }
            let data = if let Some(cached) = self.trees.get(&oid) {
                Rc::clone(cached)
            } else {
                let object = (self.read_tree)(&oid).map_err(WalkError::Read)?;
                if object.kind != "tree" || object.oid != oid || !object.matches_name() {
                    return Err(WalkError::Mismatched { oid });
                }
                self.validate_entries(&object.data)?;
                let shared = Rc::new(object.data);
                self.trees.insert(oid, Rc::clone(&shared));
                shared
            };
            path.push(b'/');
            stack.push(Frame {
                prefix: path,
                data,
                offset: 0,
            });
        }
        Ok(())
    }
}

fn parse_octal_mode(digits: &[u8]) -> Option<u32> {
    let mut mode = 0u32;
    for &d in digits {
        mode = mode.checked_mul(8)?.checked_add(u32::from(d - b'0'))?;
    }
    Some(mode)
}

fn next_entry<'a>(data: &'a [u8], offset: &mut usize, raw_len: usize) -> Option<Entry<'a>> {
    let rest = data.get(*offset..)?;
    if rest.is_empty() {
        return None;
    }
    let digits = rest.iter().position(|b| *b == b' ')?;
    let zero_padded = rest.starts_with(b"0");
    let mode = parse_octal_mode(&rest[..digits])?;
    let named = rest.get(digits + 1..)?;
    let end = named.iter().position(|b| *b == 0)?;
    let name = &named[..end];
    let oid = named.get(end + 1..end + 1 + raw_len)?;
    *offset += digits + 1 + end + 1 + raw_len;
    Some(Entry {
        mode,
        zero_padded,
        name,
        oid,
    })
}

#[derive(Debug, PartialEq, Eq)]
struct Entry<'a> {
    mode: u32,
    zero_padded: bool,
    name: &'a [u8],
    oid: &'a [u8],
}

fn git_entry_cmp(a: &Entry<'_>, b: &Entry<'_>) -> std::cmp::Ordering {
    let len = a.name.len().min(b.name.len());
    a.name[..len].cmp(&b.name[..len]).then_with(|| {
        let next = |entry: &Entry<'_>| {
            entry
                .name
                .get(len)
                .copied()
                .unwrap_or(if entry.mode & 0o170000 == 0o040000 {
                    b'/'
                } else {
                    0
                })
        };
        next(a).cmp(&next(b))
    })
}

fn is_safe_entry_name(name: &[u8]) -> bool {
    !name.is_empty() && !matches!(name, b"." | b"..") && !name.contains(&b'/')
}

fn parse_tree_entries(data: &[u8], raw_len: usize) -> Result<Vec<Entry<'_>>, TreeListError> {
    let mut entries = Vec::new();
    let mut unsafe_entry = false;
    let mut rest = data;
    while !rest.is_empty() {
        let last_nul = rest
            .len()
            .checked_sub(raw_len + 1)
            .ok_or(TreeListError::NoAnswer)?;
        if rest.len() < raw_len + 3 || rest.get(last_nul) != Some(&0) {
            return Err(TreeListError::NoAnswer);
        }
        let digits = rest
            .iter()
            .position(|b| !(b'0'..=b'7').contains(b))
            .ok_or(TreeListError::NoAnswer)?;
        if digits == 0 || rest.get(digits) != Some(&b' ') {
            return Err(TreeListError::NoAnswer);
        }
        let zero_padded = rest.starts_with(b"0");
        let mode = parse_octal_mode(&rest[..digits]).ok_or(TreeListError::NoAnswer)?;
        let named = rest.get(digits + 1..).ok_or(TreeListError::NoAnswer)?;
        let end = named
            .iter()
            .position(|b| *b == 0)
            .ok_or(TreeListError::NoAnswer)?;
        let name = &named[..end];
        let oid = named
            .get(end + 1..end + 1 + raw_len)
            .ok_or(TreeListError::NoAnswer)?;
        if !is_safe_entry_name(name) {
            unsafe_entry = true;
        }
        entries.push(Entry {
            mode,
            zero_padded,
            name,
            oid,
        });
        rest = named
            .get(end + 1 + raw_len..)
            .ok_or(TreeListError::NoAnswer)?;
    }
    if unsafe_entry {
        return Err(TreeListError::UnsafeEntry);
    }
    Ok(entries)
}

fn commit_tree(data: &[u8], hex_len: usize) -> Option<String> {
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
