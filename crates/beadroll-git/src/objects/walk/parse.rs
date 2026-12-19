use std::collections::HashSet;

use super::{FILE_TYPE_MASK, ObjectFormat, TREE_MODE, WalkError};
#[cfg(test)]
use crate::objects::ReadError;

pub(super) struct EntrySpan {
    mode: u32,
    zero_padded: bool,
    name_start: usize,
    name_end: usize,
    oid_start: usize,
}

pub(super) struct ParsedTree {
    pub(super) raw: Vec<u8>,
    pub(super) entries: Vec<EntrySpan>,
    pub(super) local_path_bytes: usize,
    pub(super) has_dir: bool,
    pub(super) non_canonical: bool,
}

impl ParsedTree {
    pub(super) fn entry(
        &self,
        index: usize,
        format: ObjectFormat,
    ) -> Option<(u32, bool, &[u8], &[u8])> {
        let span = self.entries.get(index)?;
        let name = self.raw.get(span.name_start..span.name_end)?;
        let oid = self
            .raw
            .get(span.oid_start..span.oid_start + format.raw_len())?;
        Some((span.mode, span.zero_padded, name, oid))
    }

    pub(super) fn path_bytes_at(&self, prefix_len: usize) -> Option<usize> {
        self.entries
            .len()
            .checked_mul(prefix_len)?
            .checked_add(self.local_path_bytes)
    }
}

pub(super) fn is_dir_mode(mode: u32) -> bool {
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
pub(in crate::objects) struct Entry<'a> {
    pub(in crate::objects) mode: u32,
    pub(in crate::objects) zero_padded: bool,
    pub(in crate::objects) name: &'a [u8],
    pub(in crate::objects) oid: &'a [u8],
}

fn next_entry<'a>(
    data: &'a [u8],
    offset: &mut usize,
    format: ObjectFormat,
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
    let oid_end = oid_start.checked_add(format.raw_len()).ok_or(())?;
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
            zero_padded,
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
pub(super) struct ParseBudget {
    pub(super) remaining_entries: usize,
    pub(super) remaining_path_bytes: usize,
    pub(super) prefix_len: usize,
    pub(super) depth: usize,
    pub(super) max_depth: usize,
}

pub(super) fn parse_tree<E>(
    raw: Vec<u8>,
    format: ObjectFormat,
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
        next_entry(&raw, &mut offset, format).map_err(|()| WalkError::Malformed)?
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
pub(in crate::objects) fn parse_tree_entries(
    data: &[u8],
    format: ObjectFormat,
) -> Result<Vec<Entry<'_>>, WalkError<ReadError>> {
    let mut entries = Vec::new();
    let mut unsafe_entry = false;
    let mut offset = 0;
    while let Some((entry, _)) =
        next_entry(data, &mut offset, format).map_err(|()| WalkError::Malformed)?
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
