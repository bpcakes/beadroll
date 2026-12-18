use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

use beadroll_core::id::EventId;
use beadroll_core::state::State;

use super::branch::{merge_branch_leaf, short_id_from_leaf};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum KeyResolution<'a> {
    Direct,
    Renamed { matched_key: &'a str },
    AmbiguousRename { matched_key: &'a str },
    AmbiguousCase { matched_key: Cow<'a, str> },
}

impl KeyResolution<'_> {
    pub(super) fn rank(&self) -> u8 {
        match self {
            Self::Direct => 0,
            Self::Renamed { .. } => 1,
            Self::AmbiguousRename { .. } | Self::AmbiguousCase { .. } => 2,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct KeyHit<'a> {
    pub(super) uid: EventId,
    pub(super) resolution: KeyResolution<'a>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CaseMatch {
    PreferExact,
    CaseFolded,
}

#[derive(Default)]
struct KeyTarget {
    current: Option<EventId>,
    renamed: BTreeSet<EventId>,
}

#[derive(Default)]
struct KeyBucket {
    exact: BTreeMap<String, KeyTarget>,
}

impl KeyBucket {
    fn resolve<'a>(&'a self, raw_token: &str, mode: CaseMatch) -> Vec<KeyHit<'a>> {
        if mode == CaseMatch::PreferExact
            && let Some((canonical, target)) = self.exact.get_key_value(raw_token)
        {
            return resolve_target(canonical, target);
        }
        if self.exact.len() == 1
            && let Some((canonical, target)) = self.exact.iter().next()
        {
            return resolve_target(canonical, target);
        }
        let mut seen: BTreeMap<EventId, (&str, bool)> = BTreeMap::new();
        for (canonical, target) in &self.exact {
            if let Some(uid) = target.current {
                seen.entry(uid)
                    .and_modify(|(_, current)| *current = true)
                    .or_insert((canonical.as_str(), true));
            }
            for &uid in &target.renamed {
                seen.entry(uid).or_insert((canonical.as_str(), false));
            }
        }
        if seen.len() == 1
            && let Some((&uid, &(matched_key, is_current))) = seen.iter().next()
        {
            let resolution = if is_current {
                KeyResolution::Direct
            } else {
                KeyResolution::Renamed { matched_key }
            };
            return vec![KeyHit { uid, resolution }];
        }
        let referenced = raw_token.to_owned();
        seen.into_keys()
            .map(|uid| KeyHit {
                uid,
                resolution: KeyResolution::AmbiguousCase {
                    matched_key: Cow::Owned(referenced.clone()),
                },
            })
            .collect()
    }
}

fn resolve_target<'a>(canonical: &'a str, target: &KeyTarget) -> Vec<KeyHit<'a>> {
    let mut uids = target.renamed.clone();
    if let Some(current) = target.current {
        uids.insert(current);
    }
    let ambiguous = uids.len() > 1;
    uids.into_iter()
        .map(|uid| {
            let resolution = if ambiguous {
                KeyResolution::AmbiguousRename {
                    matched_key: canonical,
                }
            } else if target.current == Some(uid) {
                KeyResolution::Direct
            } else {
                KeyResolution::Renamed {
                    matched_key: canonical,
                }
            };
            KeyHit { uid, resolution }
        })
        .collect()
}

pub(super) struct KeyIndex {
    entries: BTreeMap<String, KeyBucket>,
    known_prefixes: BTreeSet<String>,
    default_prefix: String,
    has_unhyphenated: bool,
}

impl KeyIndex {
    pub(super) fn build(st: &State) -> Self {
        let mut entries: BTreeMap<String, KeyBucket> = BTreeMap::new();
        for (key, uid) in st.keys() {
            entries
                .entry(key.to_ascii_lowercase())
                .or_default()
                .exact
                .entry(key.clone())
                .or_default()
                .current = Some(*uid);
        }
        for rename in st.renames() {
            entries
                .entry(rename.from.to_ascii_lowercase())
                .or_default()
                .exact
                .entry(rename.from.clone())
                .or_default()
                .renamed
                .insert(rename.uid);
        }
        let default_prefix = st.key_prefix();
        let mut known_prefixes = BTreeSet::new();
        if !default_prefix.is_empty() {
            known_prefixes.insert(format!("{}-", default_prefix.to_ascii_lowercase()));
        }
        let mut has_unhyphenated = false;
        for lower_key in entries.keys() {
            let root = lower_key.split('.').next().unwrap_or(lower_key);
            if let Some((prefix, _)) = root.rsplit_once('-') {
                if !prefix.is_empty() {
                    known_prefixes.insert(format!("{prefix}-"));
                }
            } else if !lower_key.contains('-') {
                has_unhyphenated = true;
            }
        }
        Self {
            entries,
            known_prefixes,
            default_prefix,
            has_unhyphenated,
        }
    }

    pub(super) fn full_key_hits(&self, message: &str) -> Vec<KeyHit<'_>> {
        let mut hits = Vec::new();
        for chain in atom_chains(message) {
            if let Some(matched) = self.resolve_exact_chain(chain) {
                hits.extend(matched);
            }
        }
        hits
    }

    pub(super) fn branch_full_key_hits(&self, subject: &str) -> Vec<KeyHit<'_>> {
        let Some(leaf) = merge_branch_leaf(subject) else {
            return Vec::new();
        };
        self.resolve_branch_leaf_full_key(leaf).unwrap_or_default()
    }

    pub(super) fn branch_short_hits(&self, subject: &str) -> Vec<KeyHit<'_>> {
        let Some(leaf) = merge_branch_leaf(subject) else {
            return Vec::new();
        };
        if self.leaf_is_full_key_or_prefixed(leaf) {
            return Vec::new();
        }
        let Some(short) = short_id_from_leaf(leaf) else {
            return Vec::new();
        };
        if self.default_prefix.is_empty() {
            return Vec::new();
        }
        let candidate = format!("{}-{short}", self.default_prefix);
        let lower = candidate.to_ascii_lowercase();
        self.entries.get(&lower).map_or_else(Vec::new, |bucket| {
            bucket.resolve(short, CaseMatch::CaseFolded)
        })
    }

    fn leaf_is_full_key_or_prefixed(&self, leaf: &str) -> bool {
        if self.resolve_branch_leaf_full_key(leaf).is_some() {
            return true;
        }
        let lower = leaf.to_ascii_lowercase();
        self.known_prefixes
            .iter()
            .any(|prefix| lower.starts_with(prefix))
    }

    fn resolve_exact_chain(&self, chain: &str) -> Option<Vec<KeyHit<'_>>> {
        if !self.has_unhyphenated && !chain.contains('-') {
            return None;
        }
        let lower = chain.to_ascii_lowercase();
        self.entries
            .get(&lower)
            .map(|bucket| bucket.resolve(chain, CaseMatch::PreferExact))
    }

    fn resolve_branch_leaf_full_key(&self, leaf: &str) -> Option<Vec<KeyHit<'_>>> {
        if let Some(exact) = self.resolve_exact_chain(leaf) {
            return Some(exact);
        }
        let lower = leaf.to_ascii_lowercase();
        if self.has_dotted_ancestor(&lower) {
            return None;
        }
        if !leaf.contains('-') {
            return None;
        }
        for (pos, _) in leaf.rmatch_indices('-') {
            let prefix_lower = &lower[..pos];
            if !prefix_lower.contains('-') {
                break;
            }
            if let Some(bucket) = self.entries.get(prefix_lower) {
                return Some(bucket.resolve(&leaf[..pos], CaseMatch::PreferExact));
            }
            if self.has_dotted_ancestor(prefix_lower) {
                return None;
            }
        }
        None
    }

    fn has_dotted_ancestor(&self, lower_stem: &str) -> bool {
        let tail_start = lower_stem.rfind('-').map_or(0, |pos| pos + 1);
        for (rel_dot, _) in lower_stem[tail_start..].rmatch_indices('.') {
            let dot = tail_start + rel_dot;
            if self.entries.contains_key(&lower_stem[..dot]) {
                return true;
            }
        }
        false
    }
}

fn word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

struct AtomChains<'a> {
    text: &'a str,
    offset: usize,
    prev: Option<char>,
}

impl<'a> Iterator for AtomChains<'a> {
    type Item = &'a str;

    fn next(&mut self) -> Option<Self::Item> {
        let bytes = self.text.as_bytes();
        while self.offset < bytes.len() {
            let rest = &self.text[self.offset..];
            let mut chars = rest.char_indices();
            let (_, ch) = chars.next()?;
            if !word(ch) {
                self.prev = Some(ch);
                self.offset += ch.len_utf8();
                continue;
            }
            let left_ok = self.prev.is_none_or(|p| !word(p) && p != '-');
            let start = self.offset;
            let mut end = start + ch.len_utf8();
            let mut last = ch;
            while end < bytes.len() {
                let tail = &self.text[end..];
                let mut look = tail.chars();
                let Some(next_ch) = look.next() else {
                    break;
                };
                if word(next_ch)
                    || ((next_ch == '-' || next_ch == '.') && look.next().is_some_and(word))
                {
                    end += next_ch.len_utf8();
                    last = next_ch;
                } else {
                    break;
                }
            }
            self.offset = end;
            self.prev = Some(last);
            if left_ok {
                return Some(&self.text[start..end]);
            }
        }
        None
    }
}

fn atom_chains(message: &str) -> AtomChains<'_> {
    AtomChains {
        text: message,
        offset: 0,
        prev: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn atom_chains_respect_word_hyphen_and_multi_dot_boundaries() {
        let message = "éex-ab12 _ex-ab12 xex-ab12 other-ex-ab12 --ex-ab12 (ex-ab12.1), \
                       ex-ab12..ex-cd34 ex-ab12...done ex-ab12.1.2.\n- ex-ab12!";
        let chains: Vec<_> = atom_chains(message).collect();
        assert_eq!(
            chains,
            [
                "éex-ab12",
                "_ex-ab12",
                "xex-ab12",
                "other-ex-ab12",
                "ex-ab12.1",
                "ex-ab12",
                "ex-cd34",
                "ex-ab12",
                "done",
                "ex-ab12.1.2",
                "ex-ab12",
            ]
        );
    }

    #[test]
    fn case_bucket_with_one_uid_is_not_ambiguous() {
        let uid = EventId::parse("01960000-0000-7000-8000-000000000001").unwrap();
        let mut bucket = KeyBucket::default();
        bucket.exact.insert(
            "ex-ab12".to_owned(),
            KeyTarget {
                current: Some(uid),
                renamed: BTreeSet::new(),
            },
        );
        bucket.exact.insert(
            "Ex-ab12".to_owned(),
            KeyTarget {
                current: None,
                renamed: BTreeSet::from([uid]),
            },
        );
        assert_eq!(
            bucket.resolve("EX-AB12", CaseMatch::PreferExact),
            vec![KeyHit {
                uid,
                resolution: KeyResolution::Direct,
            }]
        );
    }
}
