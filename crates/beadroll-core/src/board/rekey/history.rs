mod settle;
mod verify;

pub(super) use settle::CycleBarriers;

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};

use super::super::digest::{Digest128, StandInFlag, normal_content_digest};
use super::super::parse::{ParsedLine, parse_board_line};
use super::scc::intersect_dep_slices;
use crate::id::{EventId, ReplicaId};

#[derive(Clone)]
struct ConflictVariant {
    raw: Box<[u8]>,
    deps: Box<[EventId]>,
}

struct ForkVariant {
    deps: Box<[EventId]>,
}

struct RemoteVariant {
    raw: Box<[u8]>,
}

#[derive(Clone)]
enum LocalBucket {
    Unique {
        content_digest: [u8; 32],
        deps: Box<[EventId]>,
        raw: Box<[u8]>,
    },
    Conflict {
        variants: BTreeMap<[u8; 32], ConflictVariant>,
    },
}

impl LocalBucket {
    fn settled_deps(&self) -> Box<[EventId]> {
        match self {
            Self::Unique { deps, .. } => deps.clone(),
            Self::Conflict { variants } => {
                let slices: Vec<&[EventId]> = variants.values().map(|v| v.deps.as_ref()).collect();
                intersect_dep_slices(&slices).into_boxed_slice()
            }
        }
    }

    fn stand_in_flag(&self) -> StandInFlag {
        match self {
            Self::Unique { .. } => StandInFlag::Normal,
            Self::Conflict { .. } => StandInFlag::StandIn,
        }
    }
}

fn insert_home_bucket(
    map: &mut BTreeMap<EventId, LocalBucket>,
    id: EventId,
    content_digest: [u8; 32],
    deps: Box<[EventId]>,
    raw: Box<[u8]>,
) -> bool {
    match map.get_mut(&id) {
        None => {
            map.insert(
                id,
                LocalBucket::Unique {
                    content_digest,
                    deps,
                    raw,
                },
            );
            true
        }
        Some(bucket) => match bucket {
            LocalBucket::Unique {
                content_digest: prev_digest,
                deps: prev_deps,
                raw: prev_raw,
            } => {
                if *prev_digest == content_digest && *prev_raw == raw {
                    return false;
                }
                let old_digest = *prev_digest;
                let old_raw = std::mem::take(prev_raw);
                let old_deps = std::mem::take(prev_deps);
                let mut variants = BTreeMap::new();
                variants.insert(
                    old_digest,
                    ConflictVariant {
                        raw: old_raw,
                        deps: old_deps,
                    },
                );
                variants.insert(content_digest, ConflictVariant { raw, deps });
                *bucket = LocalBucket::Conflict { variants };
                true
            }
            LocalBucket::Conflict { variants } => {
                if variants.contains_key(&content_digest) {
                    return false;
                }
                variants.insert(content_digest, ConflictVariant { raw, deps });
                true
            }
        },
    }
}

fn merge_bucket_into(
    map: &mut BTreeMap<EventId, LocalBucket>,
    id: EventId,
    incoming: &LocalBucket,
) {
    match incoming {
        LocalBucket::Unique {
            content_digest,
            deps,
            raw,
        } => {
            insert_home_bucket(map, id, *content_digest, deps.clone(), raw.clone());
        }
        LocalBucket::Conflict { variants } => {
            for (&digest, variant) in variants {
                insert_home_bucket(map, id, digest, variant.deps.clone(), variant.raw.clone());
            }
        }
    }
}

struct SettledLocal {
    deps: Box<[EventId]>,
    content_digest: [u8; 32],
    stand_in: StandInFlag,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum VerifyMemo {
    Computing,
    Unverified,
    Verified,
}

#[derive(Default)]
pub struct BoardHistoricalGraph {
    local_home: BTreeMap<EventId, LocalBucket>,
    local_by_replica: BTreeMap<ReplicaId, BTreeMap<EventId, LocalBucket>>,
    fork_home: BTreeMap<EventId, BTreeMap<[u8; 32], ForkVariant>>,
    fork_groups: BTreeMap<(ReplicaId, String), BTreeMap<EventId, LocalBucket>>,
    next_fork_seq: u64,
    remote_home: BTreeMap<EventId, BTreeMap<[u8; 32], RemoteVariant>>,
    remote_by_replica: BTreeMap<ReplicaId, BTreeMap<EventId, LocalBucket>>,
    post_merge_home: BTreeMap<EventId, LocalBucket>,
    settled_cache: BTreeMap<EventId, SettledLocal>,
    settled_deps: BTreeMap<EventId, Box<[EventId]>>,
    local_blocked: BTreeSet<EventId>,
    archive_blocked: BTreeSet<EventId>,
    merged_blocked: BTreeSet<EventId>,
    cleared_stand_ins: BTreeSet<EventId>,
    settled_ready: bool,
    verified_memo: BTreeMap<EventId, VerifyMemo>,
    verified_history_digest: Option<Digest128>,
}

impl BoardHistoricalGraph {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record_local_segment(&mut self, replica: ReplicaId, bytes: &[u8]) {
        for raw_line in bytes.split(|&byte| byte == b'\n') {
            self.record_local_line(replica, raw_line);
        }
    }

    pub fn record_local_line(&mut self, replica: ReplicaId, raw_line: &[u8]) {
        let ParsedLine::Home(record) = parse_board_line(raw_line, replica) else {
            return;
        };
        let content_digest = normal_content_digest(&record.raw);
        let raw = record.raw.into_boxed_slice();
        let rep_map = self.local_by_replica.entry(replica).or_default();
        let rep_changed = insert_home_bucket(
            rep_map,
            record.id,
            content_digest,
            record.deps.clone(),
            raw.clone(),
        );
        let all_changed = insert_home_bucket(
            &mut self.local_home,
            record.id,
            content_digest,
            record.deps,
            raw,
        );
        if rep_changed || all_changed {
            self.invalidate_caches();
        }
    }

    /// Record one archived fork segment as its own historical snapshot group for `replica`, so
    /// multiple archives from distinct fork generations are settled independently.
    pub fn record_fork_segment(&mut self, replica: ReplicaId, bytes: &[u8]) {
        let seq = self.next_fork_seq;
        self.next_fork_seq = self.next_fork_seq.saturating_add(1);
        let group = format!("__seg_{seq}");
        for raw_line in bytes.split(|&byte| byte == b'\n') {
            self.record_fork_line_in_group(replica, &group, raw_line);
        }
    }

    pub fn record_fork_line(&mut self, replica: ReplicaId, raw_line: &[u8]) {
        self.record_fork_line_in_group(replica, "", raw_line);
    }

    pub fn record_fork_line_in_group(&mut self, replica: ReplicaId, group: &str, raw_line: &[u8]) {
        let ParsedLine::Home(record) = parse_board_line(raw_line, replica) else {
            return;
        };
        let digest = normal_content_digest(&record.raw);
        let raw = record.raw.into_boxed_slice();
        let group_map = self
            .fork_groups
            .entry((replica, group.to_owned()))
            .or_default();
        let group_changed =
            insert_home_bucket(group_map, record.id, digest, record.deps.clone(), raw);
        let entries = self.fork_home.entry(record.id).or_default();
        let fork_changed = match entries.entry(digest) {
            Entry::Vacant(slot) => {
                slot.insert(ForkVariant { deps: record.deps });
                true
            }
            Entry::Occupied(_) => false,
        };
        if group_changed || fork_changed {
            self.invalidate_caches();
        }
    }

    /// Record freshly fetched remote home records strictly for conflict checks, byte-identical
    /// deduplication, and fallback post-merge cycle barriers; remote deps never enter
    /// `traversable_deps`.
    pub fn record_remote_segment(&mut self, replica: ReplicaId, bytes: &[u8]) {
        for raw_line in bytes.split(|&byte| byte == b'\n') {
            self.record_remote_line(replica, raw_line);
        }
    }

    pub fn record_remote_line(&mut self, replica: ReplicaId, raw_line: &[u8]) {
        let ParsedLine::Home(record) = parse_board_line(raw_line, replica) else {
            return;
        };
        let digest = normal_content_digest(&record.raw);
        let raw = record.raw.into_boxed_slice();
        let rep_map = self.remote_by_replica.entry(replica).or_default();
        insert_home_bucket(rep_map, record.id, digest, record.deps, raw.clone());
        let entries = self.remote_home.entry(record.id).or_default();
        entries.entry(digest).or_insert(RemoteVariant { raw });
    }

    /// Record the actual post-merge canonical surviving segments (foreign replicas + remote
    /// `old_replica`) strictly for exact post-merge cycle-barrier detection; post-merge deps
    /// never enter `traversable_deps`.
    pub fn record_post_merge_segment(&mut self, replica: ReplicaId, bytes: &[u8]) {
        for raw_line in bytes.split(|&byte| byte == b'\n') {
            self.record_post_merge_line(replica, raw_line);
        }
    }

    pub fn record_post_merge_line(&mut self, replica: ReplicaId, raw_line: &[u8]) {
        let ParsedLine::Home(record) = parse_board_line(raw_line, replica) else {
            return;
        };
        let content_digest = normal_content_digest(&record.raw);
        insert_home_bucket(
            &mut self.post_merge_home,
            record.id,
            content_digest,
            record.deps,
            record.raw.into_boxed_slice(),
        );
    }

    fn invalidate_caches(&mut self) {
        self.settled_cache.clear();
        self.settled_deps.clear();
        self.local_blocked.clear();
        self.archive_blocked.clear();
        self.merged_blocked.clear();
        self.cleared_stand_ins.clear();
        self.settled_ready = false;
        self.verified_memo.clear();
        self.verified_history_digest = None;
    }

    pub fn contains_id(&self, id: EventId) -> bool {
        self.local_home.contains_key(&id)
            || self.fork_home.contains_key(&id)
            || self.remote_home.contains_key(&id)
            || self.post_merge_home.contains_key(&id)
    }

    pub fn has_remote_exact_match(
        &self,
        id: EventId,
        raw: &[u8],
        content_digest: [u8; 32],
    ) -> bool {
        self.remote_home.get(&id).is_some_and(|entries| {
            entries.len() == 1
                && entries
                    .get(&content_digest)
                    .is_some_and(|only| only.raw.as_ref() == raw)
        })
    }

    /// Return true if any known local, archived-fork, or freshly fetched remote home record for
    /// `id` conflicts with `(own_raw, own_digest)`.
    pub fn has_conflict_with(&self, id: EventId, own_raw: &[u8], own_digest: [u8; 32]) -> bool {
        if let Some(bucket) = self.local_home.get(&id) {
            match bucket {
                LocalBucket::Conflict { .. } => return true,
                LocalBucket::Unique {
                    content_digest,
                    raw,
                    ..
                } if *content_digest != own_digest || raw.as_ref() != own_raw => return true,
                LocalBucket::Unique { .. } => {}
            }
        }
        if let Some(fork_variants) = self.fork_home.get(&id)
            && fork_variants.keys().any(|&digest| digest != own_digest)
        {
            return true;
        }
        if let Some(remote_variants) = self.remote_home.get(&id)
            && remote_variants
                .iter()
                .any(|(&digest, v)| digest != own_digest || v.raw.as_ref() != own_raw)
        {
            return true;
        }
        false
    }
}
