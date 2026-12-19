mod parse;

use std::collections::{BTreeMap, HashMap};
use std::rc::Rc;

#[cfg(test)]
pub(super) use parse::parse_tree_entries;
use parse::{ParseBudget, ParsedTree, is_dir_mode, parse_tree};

use super::{Object, ObjectKind, Objects, ReadError, root_tree_bounded};
use crate::{ObjectFormat, Oid};

pub const MAX_TREE_DEPTH: usize = 2048;
pub const MAX_TREE_ENTRIES: usize = 524_288;
pub const MAX_TREE_PATH_BYTES: usize = 64 * 1024 * 1024;
pub const MAX_TREE_RAW_BYTES: usize = 96 * 1024 * 1024;
pub const REGULAR_BLOB: u32 = 0o100644;

const FILE_TYPE_MASK: u32 = 0o170000;
const TREE_MODE: u32 = 0o040000;
const FILE_MODE: u32 = 0o100000;
const EXEC_BLOB: u32 = 0o100755;
const SYMLINK_MODE: u32 = 0o120000;
const GITLINK_MODE: u32 = 0o160000;

pub fn tree_mode_to_mktree(mode: u32) -> Option<(&'static str, ObjectKind)> {
    match mode {
        TREE_MODE => Some(("040000", ObjectKind::Tree)),
        REGULAR_BLOB => Some(("100644", ObjectKind::Blob)),
        EXEC_BLOB => Some(("100755", ObjectKind::Blob)),
        SYMLINK_MODE => Some(("120000", ObjectKind::Blob)),
        GITLINK_MODE => Some(("160000", ObjectKind::Commit)),
        _ => None,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RootEntry {
    pub mode: u32,
    pub name: Vec<u8>,
    pub oid: Oid,
    pub walked_entries: usize,
    pub walked_path_bytes: usize,
    pub walked_raw_bytes: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TreeEntry {
    pub mode: u32,
    pub path: Vec<u8>,
    pub oid: Oid,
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
    NotCommit { kind: ObjectKind },
    NotTree { kind: ObjectKind, oid: Oid },
    Mismatched { kind: ObjectKind, oid: Oid },
    UnsafeEntry,
    TooDeep,
    TooLarge,
}

impl<E> WalkError<E> {
    pub fn map_read<F>(self, map: impl FnOnce(E) -> F) -> WalkError<F> {
        match self {
            WalkError::Read(error) => WalkError::Read(map(error)),
            WalkError::Malformed => WalkError::Malformed,
            WalkError::MalformedCommit => WalkError::MalformedCommit,
            WalkError::MalformedTag => WalkError::MalformedTag,
            WalkError::TooManyTags => WalkError::TooManyTags,
            WalkError::NotCommit { kind } => WalkError::NotCommit { kind },
            WalkError::NotTree { kind, oid } => WalkError::NotTree { kind, oid },
            WalkError::Mismatched { kind, oid } => WalkError::Mismatched { kind, oid },
            WalkError::UnsafeEntry => WalkError::UnsafeEntry,
            WalkError::TooDeep => WalkError::TooDeep,
            WalkError::TooLarge => WalkError::TooLarge,
        }
    }
}

#[derive(Debug)]
pub struct TreeListing {
    pub files: Vec<TreeEntry>,
    pub subtrees: BTreeMap<Vec<u8>, Oid>,
    pub duplicate_subtrees: Vec<Vec<u8>>,
    pub non_canonical_subtrees: Vec<Vec<u8>>,
    pub root_entries: Vec<RootEntry>,
    pub non_canonical: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct TreeWalkLimits {
    pub(super) max_depth: usize,
    pub(super) max_entries: usize,
    pub(super) max_path_bytes: usize,
    pub(super) max_raw_bytes: usize,
}

impl TreeWalkLimits {
    pub(super) const DEFAULT: Self = Self {
        max_depth: MAX_TREE_DEPTH,
        max_entries: MAX_TREE_ENTRIES,
        max_path_bytes: MAX_TREE_PATH_BYTES,
        max_raw_bytes: MAX_TREE_RAW_BYTES,
    };
}

#[cfg(test)]
pub(super) fn list_tree(
    objects: &mut Objects,
    tip: &Oid,
) -> Result<Vec<(Vec<u8>, Oid)>, WalkError<ReadError>> {
    Ok(list_tree_with_subtrees(objects, tip)?
        .files
        .into_iter()
        .map(|entry| (entry.path, entry.oid))
        .collect())
}

pub fn list_tree_with_subtrees(
    objects: &mut Objects,
    tip: &Oid,
) -> Result<TreeListing, WalkError<ReadError>> {
    let root = root_tree_bounded(objects, tip, MAX_TREE_RAW_BYTES)?;
    walk_tree_with_subtrees(root, |oid, max_bytes| objects.get_bounded(oid, max_bytes))
}

pub fn walk_tree_with_subtrees<E>(
    root: Object,
    read_tree: impl FnMut(&Oid, usize) -> Result<Object, WalkError<E>>,
) -> Result<TreeListing, WalkError<E>> {
    walk_tree_with_limits(root, TreeWalkLimits::DEFAULT, read_tree)
}

pub(super) fn walk_tree_with_limits<E>(
    root: Object,
    limits: TreeWalkLimits,
    read_tree: impl FnMut(&Oid, usize) -> Result<Object, WalkError<E>>,
) -> Result<TreeListing, WalkError<E>> {
    if root.data.len() > limits.max_raw_bytes {
        return Err(WalkError::TooLarge);
    }
    if !root.matches_name() {
        return Err(WalkError::Mismatched {
            kind: root.kind,
            oid: root.oid,
        });
    }
    if root.kind != ObjectKind::Tree {
        return Err(WalkError::NotTree {
            kind: root.kind,
            oid: root.oid,
        });
    }
    let mut listing = Listing {
        read_tree,
        format: root.oid.format(),
        trees: HashMap::new(),
        rows: Vec::new(),
        subtrees: BTreeMap::new(),
        duplicate_subtrees: Vec::new(),
        non_canonical_subtrees: Vec::new(),
        root_entries: Vec::new(),
        entries: 0,
        path_bytes: 0,
        raw_bytes: 0,
        next_root_index: 1,
        non_canonical: false,
    };
    listing.walk(root.data, limits)?;
    Ok(TreeListing {
        files: listing.rows,
        subtrees: listing.subtrees,
        duplicate_subtrees: listing.duplicate_subtrees,
        non_canonical_subtrees: listing.non_canonical_subtrees,
        root_entries: listing.root_entries,
        non_canonical: listing.non_canonical,
    })
}

struct PendingRoot {
    mode: u32,
    name: Vec<u8>,
    oid: Oid,
    root_index: usize,
    start_entries: usize,
    start_path_bytes: usize,
    start_raw_bytes: usize,
    shared_raw_bytes: usize,
}

struct Frame {
    prefix: Vec<u8>,
    tree: Rc<ParsedTree>,
    index: usize,
}

struct Listing<F> {
    read_tree: F,
    format: ObjectFormat,
    trees: HashMap<Oid, (Rc<ParsedTree>, usize)>,
    rows: Vec<TreeEntry>,
    subtrees: BTreeMap<Vec<u8>, Oid>,
    duplicate_subtrees: Vec<Vec<u8>>,
    non_canonical_subtrees: Vec<Vec<u8>>,
    root_entries: Vec<RootEntry>,
    entries: usize,
    path_bytes: usize,
    raw_bytes: usize,
    next_root_index: usize,
    non_canonical: bool,
}

impl<E, F: FnMut(&Oid, usize) -> Result<Object, WalkError<E>>> Listing<F> {
    fn parse_budget(&self, limits: TreeWalkLimits, prefix_len: usize, depth: usize) -> ParseBudget {
        ParseBudget {
            remaining_entries: limits.max_entries.saturating_sub(self.entries),
            remaining_path_bytes: limits.max_path_bytes.saturating_sub(self.path_bytes),
            prefix_len,
            depth,
            max_depth: limits.max_depth,
        }
    }

    fn charge_raw(&mut self, bytes: usize, limits: TreeWalkLimits) -> Result<(), WalkError<E>> {
        let next = self
            .raw_bytes
            .checked_add(bytes)
            .ok_or(WalkError::TooLarge)?;
        if next > limits.max_raw_bytes {
            return Err(WalkError::TooLarge);
        }
        self.raw_bytes = next;
        Ok(())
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

    fn finish_root(&mut self, active_root: &mut Option<PendingRoot>) {
        if let Some(root) = active_root.take() {
            let dir_bytes = root.name.len().saturating_add(1);
            self.root_entries.push(RootEntry {
                mode: root.mode,
                name: root.name,
                oid: root.oid,
                walked_entries: 1usize.saturating_add(self.entries - root.start_entries),
                walked_path_bytes: dir_bytes
                    .saturating_add(self.path_bytes - root.start_path_bytes),
                walked_raw_bytes: (self.raw_bytes - root.start_raw_bytes)
                    .saturating_add(root.shared_raw_bytes),
            });
        }
    }

    fn load_subtree(
        &mut self,
        oid: Oid,
        prefix_len: usize,
        depth: usize,
        limits: TreeWalkLimits,
        active_root: Option<&mut PendingRoot>,
    ) -> Result<Rc<ParsedTree>, WalkError<E>> {
        if let Some((cached, last_root)) = self.trees.get_mut(&oid) {
            let cached = Rc::clone(cached);
            if let Some(root) = active_root
                && *last_root != root.root_index
            {
                *last_root = root.root_index;
                root.shared_raw_bytes = root.shared_raw_bytes.saturating_add(cached.raw.len());
            }
            self.charge_frame(&cached, prefix_len, depth, limits)?;
            return Ok(cached);
        }
        let remaining_raw = limits.max_raw_bytes.saturating_sub(self.raw_bytes);
        let object = (self.read_tree)(&oid, remaining_raw)?;
        if object.data.len() > remaining_raw {
            return Err(WalkError::TooLarge);
        }
        if object.oid != oid || !object.matches_name() {
            return Err(WalkError::Mismatched {
                kind: object.kind,
                oid,
            });
        }
        if object.kind != ObjectKind::Tree {
            return Err(WalkError::NotTree {
                kind: object.kind,
                oid,
            });
        }
        self.charge_raw(object.data.len(), limits)?;
        let child_budget = self.parse_budget(limits, prefix_len, depth);
        let parsed = Rc::new(parse_tree(object.data, self.format, child_budget)?);
        self.non_canonical |= parsed.non_canonical;
        self.charge_frame(&parsed, prefix_len, depth, limits)?;
        let root_index = active_root.map_or(0, |root| root.root_index);
        self.trees.insert(oid, (Rc::clone(&parsed), root_index));
        Ok(parsed)
    }

    fn walk(&mut self, root_data: Vec<u8>, limits: TreeWalkLimits) -> Result<(), WalkError<E>> {
        self.charge_raw(root_data.len(), limits)?;
        let root_budget = self.parse_budget(limits, 0, 1);
        let root_tree = Rc::new(parse_tree(root_data, self.format, root_budget)?);
        self.non_canonical |= root_tree.non_canonical;
        self.charge_frame(&root_tree, 0, 1, limits)?;
        let mut active_root: Option<PendingRoot> = None;
        let mut stack = vec![Frame {
            prefix: Vec::new(),
            tree: root_tree,
            index: 0,
        }];
        while !stack.is_empty() {
            let depth = stack.len();
            if depth == 1 {
                self.finish_root(&mut active_root);
            }
            let Some(frame) = stack.last_mut() else {
                break;
            };
            let Some((mode, zero_padded, name, raw_oid)) =
                frame.tree.entry(frame.index, self.format)
            else {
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
            let oid = Oid::from_raw(raw_oid, self.format).ok_or(WalkError::Malformed)?;
            let mut path = Vec::with_capacity(path_len);
            path.extend_from_slice(&frame.prefix);
            path.extend_from_slice(name);
            if !is_dir {
                if depth == 1 {
                    self.root_entries.push(RootEntry {
                        mode,
                        name: name.to_vec(),
                        oid: oid.clone(),
                        walked_entries: 1,
                        walked_path_bytes: name.len(),
                        walked_raw_bytes: 0,
                    });
                }
                self.rows.push(TreeEntry { mode, path, oid });
                continue;
            }
            if depth == 1 {
                let root_index = self.next_root_index;
                self.next_root_index += 1;
                active_root = Some(PendingRoot {
                    mode,
                    name: name.to_vec(),
                    oid: oid.clone(),
                    root_index,
                    start_entries: self.entries,
                    start_path_bytes: self.path_bytes,
                    start_raw_bytes: self.raw_bytes,
                    shared_raw_bytes: 0,
                });
            }
            let mut subtree_non_canonical = zero_padded;
            if mode != TREE_MODE {
                self.non_canonical = true;
                subtree_non_canonical = true;
            }
            if self.subtrees.insert(path.clone(), oid.clone()).is_some() {
                self.duplicate_subtrees.push(path.clone());
                self.non_canonical = true;
            }
            let subtree_path = path.clone();
            path.push(b'/');
            let tree =
                self.load_subtree(oid, path.len(), depth + 1, limits, active_root.as_mut())?;
            if subtree_non_canonical || tree.non_canonical {
                self.non_canonical_subtrees.push(subtree_path);
            }
            stack.push(Frame {
                prefix: path,
                tree,
                index: 0,
            });
        }
        self.finish_root(&mut active_root);
        Ok(())
    }
}
