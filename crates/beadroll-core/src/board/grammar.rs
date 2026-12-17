use std::collections::BTreeSet;

use sha2::{Digest as _, Sha256};

use super::manifest::is_valid_board_handle;
use crate::id::EventId;
use crate::text::b36;

pub const BOARD_MAX_EVENT_BYTES: usize = 262_144;
pub const BOARD_MAX_BODY_BYTES: usize = 65_536;
pub const BOARD_MAX_REASON_BYTES: usize = 1_024;
pub const BOARD_MAX_REQUESTED_HANDLES: usize = 32;
pub const BOARD_MAX_DEPS: usize = 1_024;
pub const BOARD_MAX_CHANNEL_BYTES: usize = 120;

pub const THREAD_SHORT_ID_MIN_LEN: usize = 7;
pub const REPLY_SHORT_ID_MIN_LEN: usize = 8;
const SHORT_DIGEST_MIN_LEN: usize = 50;

pub fn is_valid_board_channel(channel: &str) -> bool {
    if channel.is_empty() || channel.len() > BOARD_MAX_CHANNEL_BYTES {
        return false;
    }
    let mut segments = channel.split('/');
    let Some(first) = segments.next() else {
        return false;
    };
    if !is_valid_channel_segment(first) || EventId::parse(first).is_some() {
        return false;
    }
    segments.all(is_valid_channel_segment)
}

fn is_valid_channel_segment(segment: &str) -> bool {
    let bytes = segment.as_bytes();
    let Some(&first) = bytes.first() else {
        return false;
    };
    if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
        return false;
    }
    bytes[1..]
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-'))
}

pub fn is_valid_board_mention(handle: &str) -> bool {
    handle == "all" || is_valid_board_handle(handle)
}

pub fn extract_mentions(body: &str) -> Vec<String> {
    let mut found = BTreeSet::new();
    let mut iter = body.char_indices().peekable();
    let mut prev: Option<char> = None;

    while let Some((at_idx, ch)) = iter.next() {
        if ch != '@' {
            prev = Some(ch);
            continue;
        }
        let valid_before = prev.is_none_or(|p| !p.is_alphanumeric() && p != '_' && p != '@');
        prev = Some('@');
        if !valid_before {
            continue;
        }
        let token_start = at_idx + 1;
        let mut token_end = token_start;
        while let Some(&(next_idx, next_ch)) = iter.peek() {
            if is_mention_scan_char(next_ch) {
                token_end = next_idx + next_ch.len_utf8();
                prev = Some(next_ch);
                iter.next();
            } else {
                break;
            }
        }
        let valid_after = iter
            .peek()
            .is_none_or(|&(_, after)| !after.is_alphanumeric() && after != '_');
        if !valid_after || token_end == token_start {
            continue;
        }
        let raw = &body[token_start..token_end];
        let trimmed = raw.trim_end_matches(['.', '-']);
        if trimmed.is_empty() || trimmed.len() > 64 {
            continue;
        }
        let lowered = trimmed.to_ascii_lowercase();
        if is_valid_board_mention(&lowered) {
            found.insert(lowered);
        }
    }

    found.into_iter().collect()
}

fn is_mention_scan_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-')
}

pub fn short_id_digest(uid: EventId) -> String {
    let text = uid.to_string();
    let mut encoded = b36(&Sha256::digest(text.as_bytes()));
    while encoded.len() < SHORT_DIGEST_MIN_LEN {
        encoded.push('0');
    }
    encoded
}

pub fn is_lower_b36(text: &str) -> bool {
    !text.is_empty()
        && text
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
}

pub fn looks_like_thread_id(prefix: &str, input: &str) -> bool {
    if EventId::parse(input).is_some() {
        return true;
    }
    strip_prefixed_slug(prefix, input, THREAD_SHORT_ID_MIN_LEN).is_some()
}

pub fn looks_like_reply_id(input: &str) -> bool {
    strip_prefixed_slug("m", input, REPLY_SHORT_ID_MIN_LEN).is_some()
}

fn strip_prefixed_slug<'a>(prefix: &str, input: &'a str, min_len: usize) -> Option<&'a str> {
    let rest = input.strip_prefix(prefix)?.strip_prefix('-')?;
    (rest.len() >= min_len && is_lower_b36(rest)).then_some(rest)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IdLookupError {
    NotFound,
    Ambiguous(Vec<EventId>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TargetMatch {
    Thread(EventId),
    Channel(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TargetError {
    InvalidChannel,
    ThreadNotFound,
    AmbiguousId(Vec<EventId>),
    AmbiguousTarget {
        threads: Vec<EventId>,
        channel: String,
    },
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ShortIdTable {
    min_len: usize,
    entries: Vec<ShortIdEntry>,
    by_uid: Vec<(EventId, usize)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ShortIdEntry {
    digest: String,
    uid: EventId,
    display_len: usize,
}

impl ShortIdTable {
    pub fn build(uids: impl IntoIterator<Item = EventId>, min_len: usize) -> Self {
        let mut entries: Vec<ShortIdEntry> = uids
            .into_iter()
            .map(|uid| ShortIdEntry {
                digest: short_id_digest(uid),
                uid,
                display_len: min_len,
            })
            .collect();
        entries.sort_unstable_by(|a, b| a.digest.cmp(&b.digest).then_with(|| a.uid.cmp(&b.uid)));
        entries.dedup_by_key(|entry| entry.uid);

        let count = entries.len();
        for idx in 0..count {
            let mut lcp = 0usize;
            if let Some(prev) = idx.checked_sub(1).and_then(|p| entries.get(p)) {
                lcp = lcp.max(common_prefix_len(&prev.digest, &entries[idx].digest));
            }
            if let Some(next) = entries.get(idx + 1) {
                lcp = lcp.max(common_prefix_len(&entries[idx].digest, &next.digest));
            }
            let max_len = entries[idx].digest.len();
            entries[idx].display_len = min_len.max(lcp.saturating_add(1)).min(max_len);
        }

        let mut by_uid: Vec<(EventId, usize)> = entries
            .iter()
            .enumerate()
            .map(|(idx, entry)| (entry.uid, idx))
            .collect();
        by_uid.sort_unstable_by_key(|(uid, _)| *uid);

        Self {
            min_len,
            entries,
            by_uid,
        }
    }

    pub fn suffix_of(&self, uid: EventId) -> Option<&str> {
        let pos = self.by_uid.binary_search_by_key(&uid, |(id, _)| *id).ok()?;
        let entry_idx = self.by_uid.get(pos)?.1;
        let entry = self.entries.get(entry_idx)?;
        entry.digest.get(..entry.display_len)
    }

    pub fn format_with(&self, prefix: &str, uid: EventId) -> Option<String> {
        Some(format!("{prefix}-{}", self.suffix_of(uid)?))
    }

    pub fn resolve_slug(&self, slug: &str) -> Result<EventId, IdLookupError> {
        if slug.len() < self.min_len || !is_lower_b36(slug) {
            return Err(IdLookupError::NotFound);
        }
        let start = self
            .entries
            .partition_point(|entry| entry.digest.as_str() < slug);
        let mut matches = Vec::new();
        for entry in self.entries.get(start..).unwrap_or_default() {
            if entry.digest.starts_with(slug) {
                matches.push(entry.uid);
            } else {
                break;
            }
        }
        match matches.as_slice() {
            [] => Err(IdLookupError::NotFound),
            [only] => Ok(*only),
            _ => {
                matches.sort_unstable();
                Err(IdLookupError::Ambiguous(matches))
            }
        }
    }

    pub fn resolve_prefixed(&self, prefix: &str, input: &str) -> Result<EventId, IdLookupError> {
        if let Some(uid) = EventId::parse(input) {
            return self
                .by_uid
                .binary_search_by_key(&uid, |(id, _)| *id)
                .map(|_| uid)
                .map_err(|_| IdLookupError::NotFound);
        }
        let Some(slug) = strip_prefixed_slug(prefix, input, self.min_len) else {
            return Err(IdLookupError::NotFound);
        };
        self.resolve_slug(slug)
    }
}

fn common_prefix_len(a: &str, b: &str) -> usize {
    a.as_bytes()
        .iter()
        .zip(b.as_bytes())
        .take_while(|(x, y)| x == y)
        .count()
}
