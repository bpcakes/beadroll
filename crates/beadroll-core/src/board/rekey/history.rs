use std::collections::{BTreeMap, BTreeSet, VecDeque};

use super::super::digest::{
    Digest128, StandInFlag, compute_ancestry_digest, normal_content_digest, stand_in_content_digest,
};
use super::super::parse::{ParsedLine, parse_board_line};
use super::super::state::BoardProjection;
use crate::id::{EventId, ReplicaId};

struct ConflictVariant {
    raw: Box<[u8]>,
    deps: Box<[EventId]>,
}

struct ForkVariant {
    content_digest: [u8; 32],
    deps: Box<[EventId]>,
}

enum LocalBucket {
    Unique {
        content_digest: [u8; 32],
        deps: Box<[EventId]>,
        raw: Box<[u8]>,
    },
    Conflict {
        variants: Vec<ConflictVariant>,
    },
}

struct SettledLocal {
    deps: Box<[EventId]>,
    content_digest: [u8; 32],
    stand_in: StandInFlag,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DigestMemo {
    Computing,
    Unplaced,
    Placed(Digest128),
}

#[derive(Default)]
pub struct BoardHistoricalGraph {
    local_home: BTreeMap<EventId, LocalBucket>,
    fork_home: BTreeMap<EventId, Vec<ForkVariant>>,
    settled_cache: BTreeMap<EventId, SettledLocal>,
    digest_memo: BTreeMap<EventId, DigestMemo>,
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
        let id = record.id;
        let deps = record.deps;
        let raw = record.raw.into_boxed_slice();
        self.settled_cache.clear();
        self.digest_memo.clear();

        match self.local_home.get_mut(&id) {
            None => {
                self.local_home.insert(
                    id,
                    LocalBucket::Unique {
                        content_digest,
                        deps,
                        raw,
                    },
                );
            }
            Some(bucket) => match bucket {
                LocalBucket::Unique {
                    content_digest: prev_digest,
                    deps: prev_deps,
                    raw: prev_raw,
                } => {
                    if *prev_digest == content_digest && *prev_raw == raw {
                        return;
                    }
                    let old_raw = std::mem::take(prev_raw);
                    let old_deps = std::mem::take(prev_deps);
                    *bucket = LocalBucket::Conflict {
                        variants: vec![
                            ConflictVariant {
                                raw: old_raw,
                                deps: old_deps,
                            },
                            ConflictVariant { raw, deps },
                        ],
                    };
                }
                LocalBucket::Conflict { variants } => {
                    if variants.iter().any(|existing| existing.raw == raw) {
                        return;
                    }
                    variants.push(ConflictVariant { raw, deps });
                }
            },
        }
    }

    pub fn record_fork_segment(&mut self, replica: ReplicaId, bytes: &[u8]) {
        for raw_line in bytes.split(|&byte| byte == b'\n') {
            self.record_fork_line(replica, raw_line);
        }
    }

    pub fn record_fork_line(&mut self, replica: ReplicaId, raw_line: &[u8]) {
        let ParsedLine::Home(record) = parse_board_line(raw_line, replica) else {
            return;
        };
        let digest = normal_content_digest(&record.raw);
        let entries = self.fork_home.entry(record.id).or_default();
        if !entries
            .iter()
            .any(|existing| existing.content_digest == digest)
        {
            entries.push(ForkVariant {
                content_digest: digest,
                deps: record.deps,
            });
        }
    }

    pub fn contains_id(&self, id: EventId) -> bool {
        self.local_home.contains_key(&id) || self.fork_home.contains_key(&id)
    }

    pub fn ensure_settled(&mut self) {
        if !self.settled_cache.is_empty() || self.local_home.is_empty() {
            return;
        }
        for (&id, bucket) in &self.local_home {
            let settled = match bucket {
                LocalBucket::Unique {
                    content_digest,
                    deps,
                    ..
                } => SettledLocal {
                    deps: deps.clone(),
                    content_digest: *content_digest,
                    stand_in: StandInFlag::Normal,
                },
                LocalBucket::Conflict { variants } => {
                    let deps = intersect_variant_deps(variants);
                    let slices: Vec<&[u8]> = variants.iter().map(|v| v.raw.as_ref()).collect();
                    let content_digest = stand_in_content_digest(&slices);
                    SettledLocal {
                        deps,
                        content_digest,
                        stand_in: StandInFlag::StandIn,
                    }
                }
            };
            self.settled_cache.insert(id, settled);
        }
    }

    pub fn local_ancestry_digest(&mut self, root: EventId) -> Option<Digest128> {
        self.ensure_settled();
        if !self.settled_cache.contains_key(&root) {
            return None;
        }
        enum Frame {
            Enter(EventId),
            Finish(EventId),
        }
        let mut stack = vec![Frame::Enter(root)];
        while let Some(frame) = stack.pop() {
            match frame {
                Frame::Enter(id) => {
                    if self.digest_memo.contains_key(&id) {
                        continue;
                    }
                    let Some(settled) = self.settled_cache.get(&id) else {
                        self.digest_memo.insert(id, DigestMemo::Unplaced);
                        continue;
                    };
                    self.digest_memo.insert(id, DigestMemo::Computing);
                    stack.push(Frame::Finish(id));
                    for &dep in settled.deps.iter().rev() {
                        if !self.digest_memo.contains_key(&dep) {
                            stack.push(Frame::Enter(dep));
                        }
                    }
                }
                Frame::Finish(id) => {
                    let Some(settled) = self.settled_cache.get(&id) else {
                        self.digest_memo.insert(id, DigestMemo::Unplaced);
                        continue;
                    };
                    let mut dep_digests = Vec::with_capacity(settled.deps.len());
                    let mut all_placed = true;
                    for &dep in &settled.deps {
                        match self.digest_memo.get(&dep).copied() {
                            Some(DigestMemo::Placed(d)) => dep_digests.push(d),
                            _ => {
                                all_placed = false;
                                break;
                            }
                        }
                    }
                    if all_placed {
                        dep_digests.sort_unstable();
                        let digest = compute_ancestry_digest(
                            &settled.content_digest,
                            &dep_digests,
                            settled.stand_in,
                        );
                        self.digest_memo.insert(id, DigestMemo::Placed(digest));
                    } else {
                        self.digest_memo.insert(id, DigestMemo::Unplaced);
                    }
                }
            }
        }
        match self.digest_memo.get(&root).copied() {
            Some(DigestMemo::Placed(digest)) => Some(digest),
            _ => None,
        }
    }

    pub fn is_verified_surviving(&mut self, id: EventId, surviving: &BoardProjection) -> bool {
        let Some(surv_digest) = surviving.ancestry().ancestry_digest(id) else {
            return false;
        };
        if self.local_home.contains_key(&id) {
            return self.local_ancestry_digest(id) == Some(surv_digest);
        }
        if let Some(fork_variants) = self.fork_home.get(&id) {
            let Some(surv_deps) = surviving.ancestry().deps_of(id) else {
                return false;
            };
            let mut dep_digests = Vec::with_capacity(surv_deps.len());
            for &dep in surv_deps {
                let Some(d) = surviving.ancestry().ancestry_digest(dep) else {
                    return false;
                };
                dep_digests.push(d);
            }
            dep_digests.sort_unstable();
            return fork_variants.iter().any(|variant| {
                variant.deps.as_ref() == surv_deps
                    && compute_ancestry_digest(
                        &variant.content_digest,
                        &dep_digests,
                        StandInFlag::Normal,
                    ) == surv_digest
            });
        }
        true
    }

    pub fn deps_of(&mut self, id: EventId) -> Vec<EventId> {
        self.ensure_settled();
        if let Some(settled) = self.settled_cache.get(&id) {
            return settled.deps.to_vec();
        }
        let Some(variants) = self.fork_home.get(&id) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for variant in variants {
            out.extend_from_slice(&variant.deps);
        }
        out.sort_unstable();
        out.dedup();
        out
    }

    pub fn collect_reachable_past(&mut self, initial_deps: &[EventId]) -> BTreeSet<EventId> {
        let mut visited = BTreeSet::new();
        let mut queue = VecDeque::new();
        for &dep in initial_deps {
            if visited.insert(dep) {
                queue.push_back(dep);
            }
        }
        while let Some(id) = queue.pop_front() {
            for parent in self.deps_of(id) {
                if visited.insert(parent) {
                    queue.push_back(parent);
                }
            }
        }
        visited
    }

    pub fn reaches(&mut self, descendant: EventId, ancestor: EventId) -> bool {
        if descendant == ancestor {
            return false;
        }
        let direct = self.deps_of(descendant);
        if direct.binary_search(&ancestor).is_ok() {
            return true;
        }
        let mut visited = BTreeSet::new();
        let mut queue = VecDeque::new();
        for dep in direct {
            if visited.insert(dep) {
                queue.push_back(dep);
            }
        }
        while let Some(id) = queue.pop_front() {
            if id == ancestor {
                return true;
            }
            for parent in self.deps_of(id) {
                if parent == ancestor {
                    return true;
                }
                if visited.insert(parent) {
                    queue.push_back(parent);
                }
            }
        }
        false
    }
}

fn intersect_variant_deps(variants: &[ConflictVariant]) -> Box<[EventId]> {
    let Some(first) = variants.first() else {
        return Box::new([]);
    };
    let mut common: Vec<EventId> = first.deps.to_vec();
    for variant in variants.iter().skip(1) {
        common.retain(|dep| variant.deps.binary_search(dep).is_ok());
    }
    common.into_boxed_slice()
}
