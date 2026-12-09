use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use super::{Object, Objects, root_tree};
use crate::hash::hex;
use crate::session::NoAnswer;

pub const MAX_TREE_DEPTH: usize = 2048;
pub const MAX_TREE_ENTRIES: usize = 524_288;
pub const MAX_TREE_PATH_BYTES: usize = 64 * 1024 * 1024;
pub const REGULAR_BLOB: u32 = 0o100644;

const FILE_TYPE_MASK: u32 = 0o170000;
const TREE_MODE: u32 = 0o040000;
const FILE_MODE: u32 = 0o100000;
const SYMLINK_MODE: u32 = 0o120000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TreeEntry {
    pub mode: u32,
    pub path: Vec<u8>,
    pub oid: String,
}

impl TreeEntry {
    pub fn is_regular_blob(&self) -> bool {
        self.mode == REGULAR_BLOB
    }

    pub fn is_file(&self) -> bool {
        self.mode & FILE_TYPE_MASK == FILE_MODE
    }

    pub fn is_blob(&self) -> bool {
        matches!(self.mode & FILE_TYPE_MASK, FILE_MODE | SYMLINK_MODE)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WalkError<E> {
    Read(E),
    Malformed,
    MalformedCommit,
    MalformedTag,
    TooManyTags,
    NotCommit { kind: String },
    NotTree { kind: String, oid: String },
    Mismatched { kind: String, oid: String },
    UnsafeEntry,
    TooDeep,
    TooLarge,
}

#[derive(Debug)]
pub struct TreeListing {
    pub files: Vec<TreeEntry>,
    pub subtrees: HashMap<Vec<u8>, String>,
    pub non_canonical: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct TreeWalkLimits {
    pub(super) max_depth: usize,
    pub(super) max_entries: usize,
    pub(super) max_path_bytes: usize,
}

impl TreeWalkLimits {
    pub(super) const DEFAULT: Self = Self {
        max_depth: MAX_TREE_DEPTH,
        max_entries: MAX_TREE_ENTRIES,
        max_path_bytes: MAX_TREE_PATH_BYTES,
    };
}

pub fn list_tree(
    objects: &mut Objects,
    tip: &str,
) -> Result<Vec<(Vec<u8>, String)>, WalkError<NoAnswer>> {
    Ok(list_tree_with_subtrees(objects, tip)?
        .files
        .into_iter()
        .map(|entry| (entry.path, entry.oid))
        .collect())
}

pub fn list_tree_with_subtrees(
    objects: &mut Objects,
    tip: &str,
) -> Result<TreeListing, WalkError<NoAnswer>> {
    let root = root_tree(objects, tip)?;
    walk_tree_with_subtrees(&root, |oid| objects.get(oid))
}

pub fn walk_tree_with_subtrees<E>(
    root: &Object,
    read_tree: impl FnMut(&str) -> Result<Object, E>,
) -> Result<TreeListing, WalkError<E>> {
    walk_tree_with_limits(root, TreeWalkLimits::DEFAULT, read_tree)
}

pub(super) fn walk_tree_with_limits<E>(
    root: &Object,
    limits: TreeWalkLimits,
    read_tree: impl FnMut(&str) -> Result<Object, E>,
) -> Result<TreeListing, WalkError<E>> {
    if !root.matches_name() {
        return Err(WalkError::Mismatched {
            kind: root.kind.clone(),
            oid: root.oid.clone(),
        });
    }
    if root.kind != "tree" {
        return Err(WalkError::NotTree {
            kind: root.kind.clone(),
            oid: root.oid.clone(),
        });
    }
    let mut listing = Listing {
        read_tree,
        raw_len: root.oid.len() / 2,
        trees: HashMap::new(),
        rows: Vec::new(),
        subtrees: HashMap::new(),
        entries: 0,
        path_bytes: 0,
        non_canonical: false,
    };
    listing.walk(root.data.clone(), limits)?;
    Ok(TreeListing {
        files: listing.rows,
        subtrees: listing.subtrees,
        non_canonical: listing.non_canonical,
    })
}

struct EntrySpan {
    mode: u32,
    name_start: usize,
    name_end: usize,
    oid_start: usize,
}

struct ParsedTree {
    raw: Vec<u8>,
    entries: Vec<EntrySpan>,
    local_path_bytes: usize,
    has_dir: bool,
    non_canonical: bool,
}

impl ParsedTree {
    fn entry(&self, index: usize, raw_len: usize) -> Option<(u32, &[u8], &[u8])> {
        let span = self.entries.get(index)?;
        let name = self.raw.get(span.name_start..span.name_end)?;
        let oid = self.raw.get(span.oid_start..span.oid_start + raw_len)?;
        Some((span.mode, name, oid))
    }

    fn path_bytes_at(&self, prefix_len: usize) -> Option<usize> {
        self.entries
            .len()
            .checked_mul(prefix_len)?
            .checked_add(self.local_path_bytes)
    }
}

struct Frame {
    prefix: Vec<u8>,
    tree: Rc<ParsedTree>,
    index: usize,
}

struct Listing<F> {
    read_tree: F,
    raw_len: usize,
    trees: HashMap<String, Rc<ParsedTree>>,
    rows: Vec<TreeEntry>,
    subtrees: HashMap<Vec<u8>, String>,
    entries: usize,
    path_bytes: usize,
    non_canonical: bool,
}

impl<E, F: FnMut(&str) -> Result<Object, E>> Listing<F> {
    fn parse_budget(&self, limits: TreeWalkLimits, prefix_len: usize, depth: usize) -> ParseBudget {
        ParseBudget {
            remaining_entries: limits.max_entries.saturating_sub(self.entries),
            remaining_path_bytes: limits.max_path_bytes.saturating_sub(self.path_bytes),
            prefix_len,
            depth,
            max_depth: limits.max_depth,
        }
    }

    fn charge_frame(
        &mut self,
        tree: &ParsedTree,
        prefix_len: usize,
        depth: usize,
        limits: TreeWalkLimits,
    ) -> Result<(), WalkError<E>> {
        let entries = self
            .entries
            .checked_add(tree.entries.len())
            .ok_or(WalkError::TooLarge)?;
        let frame_path_bytes = tree.path_bytes_at(prefix_len).ok_or(WalkError::TooLarge)?;
        let path_bytes = self
            .path_bytes
            .checked_add(frame_path_bytes)
            .ok_or(WalkError::TooLarge)?;
        if entries > limits.max_entries || path_bytes > limits.max_path_bytes {
            if tree.has_dir && depth > limits.max_depth {
                return Err(WalkError::TooDeep);
            }
            return Err(WalkError::TooLarge);
        }
        self.entries = entries;
        self.path_bytes = path_bytes;
        Ok(())
    }

    fn walk(&mut self, root_data: Vec<u8>, limits: TreeWalkLimits) -> Result<(), WalkError<E>> {
        let root_budget = self.parse_budget(limits, 0, 1);
        let root_tree = Rc::new(parse_tree(root_data, self.raw_len, root_budget)?);
        self.non_canonical |= root_tree.non_canonical;
        self.charge_frame(&root_tree, 0, 1, limits)?;
        let mut stack = vec![Frame {
            prefix: Vec::new(),
            tree: root_tree,
            index: 0,
        }];
        while !stack.is_empty() {
            let depth = stack.len();
            let Some(frame) = stack.last_mut() else {
                break;
            };
            let Some((mode, name, raw_oid)) = frame.tree.entry(frame.index, self.raw_len) else {
                stack.pop();
                continue;
            };
            frame.index += 1;
            let is_dir = is_dir_mode(mode);
            if is_dir && depth > limits.max_depth {
                return Err(WalkError::TooDeep);
            }
            let path_len = frame
                .prefix
                .len()
                .checked_add(name.len())
                .and_then(|len| len.checked_add(usize::from(is_dir)))
                .ok_or(WalkError::TooLarge)?;
            let oid = hex(raw_oid);
            let mut path = Vec::with_capacity(path_len);
            path.extend_from_slice(&frame.prefix);
            path.extend_from_slice(name);
            if !is_dir {
                self.rows.push(TreeEntry { mode, path, oid });
                continue;
            }
            if mode != TREE_MODE {
                self.non_canonical = true;
            }
            if self.subtrees.insert(path.clone(), oid.clone()).is_some() {
                self.non_canonical = true;
            }
            path.push(b'/');
            let tree = if let Some(cached) = self.trees.get(&oid) {
                let cached = Rc::clone(cached);
                self.charge_frame(&cached, path.len(), depth + 1, limits)?;
                cached
            } else {
                let object = (self.read_tree)(&oid).map_err(WalkError::Read)?;
                if object.oid != oid || !object.matches_name() {
                    return Err(WalkError::Mismatched {
                        kind: object.kind,
                        oid,
                    });
                }
                if object.kind != "tree" {
                    return Err(WalkError::NotTree {
                        kind: object.kind,
                        oid,
                    });
                }
                let child_budget = self.parse_budget(limits, path.len(), depth + 1);
                let parsed = Rc::new(parse_tree(object.data, self.raw_len, child_budget)?);
                self.non_canonical |= parsed.non_canonical;
                self.charge_frame(&parsed, path.len(), depth + 1, limits)?;
                self.trees.insert(oid, Rc::clone(&parsed));
                parsed
            };
            stack.push(Frame {
                prefix: path,
                tree,
                index: 0,
            });
        }
        Ok(())
    }
}

fn is_dir_mode(mode: u32) -> bool {
    mode & FILE_TYPE_MASK == TREE_MODE
}

fn parse_octal_mode(digits: &[u8]) -> Option<u32> {
    let mut mode = 0u32;
    for &d in digits {
        if !(b'0'..=b'7').contains(&d) {
            return None;
        }
        mode = mode.checked_mul(8)?.checked_add(u32::from(d - b'0'))?;
    }
    (mode <= 0o177777).then_some(mode)
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Entry<'a> {
    pub(super) mode: u32,
    pub(super) zero_padded: bool,
    pub(super) name: &'a [u8],
    pub(super) oid: &'a [u8],
}

fn next_entry<'a>(
    data: &'a [u8],
    offset: &mut usize,
    raw_len: usize,
) -> Result<Option<(Entry<'a>, EntrySpan)>, ()> {
    let rest = data.get(*offset..).ok_or(())?;
    if rest.is_empty() {
        return Ok(None);
    }
    let digits = rest
        .iter()
        .position(|b| !(b'0'..=b'7').contains(b))
        .ok_or(())?;
    if digits == 0 || rest.get(digits) != Some(&b' ') {
        return Err(());
    }
    let zero_padded = rest.starts_with(b"0");
    let mode = parse_octal_mode(&rest[..digits]).ok_or(())?;
    let name_start = *offset + digits + 1;
    let named = data.get(name_start..).ok_or(())?;
    let name_len = named.iter().position(|b| *b == 0).ok_or(())?;
    let name_end = name_start + name_len;
    let oid_start = name_end + 1;
    let oid_end = oid_start.checked_add(raw_len).ok_or(())?;
    let oid = data.get(oid_start..oid_end).ok_or(())?;
    let name = &data[name_start..name_end];
    *offset = oid_end;
    Ok(Some((
        Entry {
            mode,
            zero_padded,
            name,
            oid,
        },
        EntrySpan {
            mode,
            name_start,
            name_end,
            oid_start,
        },
    )))
}

fn git_entry_cmp(a: (&[u8], u32), b: (&[u8], u32)) -> std::cmp::Ordering {
    let len = a.0.len().min(b.0.len());
    a.0[..len].cmp(&b.0[..len]).then_with(|| {
        let next = |(name, mode): (&[u8], u32)| {
            name.get(len)
                .copied()
                .unwrap_or(if is_dir_mode(mode) { b'/' } else { 0 })
        };
        next(a).cmp(&next(b))
    })
}

fn is_safe_entry_name(name: &[u8]) -> bool {
    !name.is_empty() && !matches!(name, b"." | b"..") && !name.contains(&b'/')
}

#[derive(Clone, Copy)]
struct ParseBudget {
    remaining_entries: usize,
    remaining_path_bytes: usize,
    prefix_len: usize,
    depth: usize,
    max_depth: usize,
}

fn parse_tree<E>(
    raw: Vec<u8>,
    raw_len: usize,
    budget: ParseBudget,
) -> Result<ParsedTree, WalkError<E>> {
    let mut entries = Vec::new();
    let mut seen = HashSet::new();
    let mut previous: Option<(&[u8], u32)> = None;
    let mut non_canonical = false;
    let mut unsafe_entry = false;
    let mut saw_too_deep = false;
    let mut has_dir = false;
    let mut parsed_entries = 0usize;
    let mut parsed_path_bytes = 0usize;
    let mut local_path_bytes = 0usize;
    let mut offset = 0;
    while let Some((entry, span)) =
        next_entry(&raw, &mut offset, raw_len).map_err(|()| WalkError::Malformed)?
    {
        if !is_safe_entry_name(entry.name) {
            unsafe_entry = true;
        }
        let is_dir = is_dir_mode(entry.mode);
        has_dir |= is_dir;
        if is_dir && budget.depth > budget.max_depth {
            saw_too_deep = true;
        }
        parsed_entries = parsed_entries.checked_add(1).ok_or(WalkError::TooLarge)?;
        let local_len = entry
            .name
            .len()
            .checked_add(usize::from(is_dir))
            .ok_or(WalkError::TooLarge)?;
        local_path_bytes = local_path_bytes
            .checked_add(local_len)
            .ok_or(WalkError::TooLarge)?;
        let entry_path_len = budget
            .prefix_len
            .checked_add(local_len)
            .ok_or(WalkError::TooLarge)?;
        parsed_path_bytes = parsed_path_bytes
            .checked_add(entry_path_len)
            .ok_or(WalkError::TooLarge)?;
        if parsed_entries > budget.remaining_entries
            || parsed_path_bytes > budget.remaining_path_bytes
        {
            if unsafe_entry {
                return Err(WalkError::UnsafeEntry);
            }
            if saw_too_deep {
                return Err(WalkError::TooDeep);
            }
            return Err(WalkError::TooLarge);
        }
        if entry.zero_padded
            || !seen.insert(entry.name)
            || previous.is_some_and(|prev| {
                git_entry_cmp(prev, (entry.name, entry.mode)) != std::cmp::Ordering::Less
            })
        {
            non_canonical = true;
        }
        previous = Some((entry.name, entry.mode));
        entries.push(span);
    }
    if unsafe_entry {
        return Err(WalkError::UnsafeEntry);
    }
    Ok(ParsedTree {
        raw,
        entries,
        local_path_bytes,
        has_dir,
        non_canonical,
    })
}

#[cfg(test)]
pub(super) fn parse_tree_entries(
    data: &[u8],
    raw_len: usize,
) -> Result<Vec<Entry<'_>>, WalkError<NoAnswer>> {
    let mut entries = Vec::new();
    let mut unsafe_entry = false;
    let mut offset = 0;
    while let Some((entry, _)) =
        next_entry(data, &mut offset, raw_len).map_err(|()| WalkError::Malformed)?
    {
        if !is_safe_entry_name(entry.name) {
            unsafe_entry = true;
        }
        entries.push(entry);
    }
    if unsafe_entry {
        return Err(WalkError::UnsafeEntry);
    }
    Ok(entries)
}
