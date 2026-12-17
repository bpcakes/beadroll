use std::collections::{BTreeMap, BTreeSet, VecDeque};

use super::super::ancestry::PlacedKind;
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
enum VerifyMemo {
    Computing,
    Unverified,
    Verified,
}

#[derive(Default)]
pub struct BoardHistoricalGraph {
    local_home: BTreeMap<EventId, LocalBucket>,
    fork_home: BTreeMap<EventId, Vec<ForkVariant>>,
    settled_cache: BTreeMap<EventId, SettledLocal>,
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
        let id = record.id;
        let deps = record.deps;
        let raw = record.raw.into_boxed_slice();
        self.invalidate_caches();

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
        if entries
            .iter()
            .any(|existing| existing.content_digest == digest)
        {
            return;
        }
        entries.push(ForkVariant {
            content_digest: digest,
            deps: record.deps,
        });
        self.invalidate_caches();
    }

    fn invalidate_caches(&mut self) {
        self.settled_cache.clear();
        self.verified_memo.clear();
        self.verified_history_digest = None;
    }

    pub fn contains_id(&self, id: EventId) -> bool {
        self.local_home.contains_key(&id) || self.fork_home.contains_key(&id)
    }

    pub fn has_local_conflict(&self, id: EventId) -> bool {
        matches!(self.local_home.get(&id), Some(LocalBucket::Conflict { .. }))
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

    /// Verify transitively (fail-closed) that `root` and every ancestor in `surviving` match
    /// unambiguous local/archived history with no UUID-replacement fork conflict.
    pub fn is_verified_surviving(&mut self, root: EventId, surviving: &BoardProjection) -> bool {
        self.ensure_settled();
        let target_digest = surviving.history_digest();
        if self.verified_history_digest != Some(target_digest) {
            self.verified_memo.clear();
            self.verified_history_digest = Some(target_digest);
        }
        enum Frame {
            Enter(EventId),
            Finish(EventId),
        }
        let mut stack = vec![Frame::Enter(root)];
        while let Some(frame) = stack.pop() {
            match frame {
                Frame::Enter(id) => {
                    if self.verified_memo.contains_key(&id) {
                        continue;
                    }
                    let Some(placed) = surviving.ancestry().get(id) else {
                        self.verified_memo.insert(id, VerifyMemo::Unverified);
                        continue;
                    };
                    self.verified_memo.insert(id, VerifyMemo::Computing);
                    stack.push(Frame::Finish(id));
                    for &dep in placed.deps.iter().rev() {
                        if !self.verified_memo.contains_key(&dep) {
                            stack.push(Frame::Enter(dep));
                        }
                    }
                }
                Frame::Finish(id) => {
                    let verdict = self.verify_single_node(id, surviving);
                    self.verified_memo.insert(id, verdict);
                }
            }
        }
        self.verified_memo.get(&root) == Some(&VerifyMemo::Verified)
    }

    fn verify_single_node(&self, id: EventId, surviving: &BoardProjection) -> VerifyMemo {
        let Some(placed) = surviving.ancestry().get(id) else {
            return VerifyMemo::Unverified;
        };
        let mut dep_digests = Vec::with_capacity(placed.deps.len());
        for &dep in &placed.deps {
            if self.verified_memo.get(&dep) != Some(&VerifyMemo::Verified) {
                return VerifyMemo::Unverified;
            }
            let Some(d) = surviving.ancestry().ancestry_digest(dep) else {
                return VerifyMemo::Unverified;
            };
            dep_digests.push(d);
        }
        dep_digests.sort_unstable();

        if let Some(settled) = self.settled_cache.get(&id) {
            let expected_stand_in = placed.kind == PlacedKind::StandIn;
            let actual_stand_in = settled.stand_in == StandInFlag::StandIn;
            if expected_stand_in != actual_stand_in || settled.deps.as_ref() != placed.deps.as_ref()
            {
                return VerifyMemo::Unverified;
            }
            if let Some(fork_variants) = self.fork_home.get(&id) {
                let any_conflict = fork_variants.iter().any(|v| {
                    v.content_digest != settled.content_digest
                        || v.deps.as_ref() != settled.deps.as_ref()
                });
                if any_conflict {
                    return VerifyMemo::Unverified;
                }
            }
            let expected =
                compute_ancestry_digest(&settled.content_digest, &dep_digests, settled.stand_in);
            return if expected == placed.ancestry_digest {
                VerifyMemo::Verified
            } else {
                VerifyMemo::Unverified
            };
        }

        if let Some([only]) = self.fork_home.get(&id).map(Vec::as_slice) {
            if placed.kind == PlacedKind::StandIn || only.deps.as_ref() != placed.deps.as_ref() {
                return VerifyMemo::Unverified;
            }
            let expected =
                compute_ancestry_digest(&only.content_digest, &dep_digests, StandInFlag::Normal);
            return if expected == placed.ancestry_digest {
                VerifyMemo::Verified
            } else {
                VerifyMemo::Unverified
            };
        }

        VerifyMemo::Unverified
    }

    /// Return safe historical parents for `id` when traversing through vanished or fork-replaced
    /// events. Always intersect direct deps across ALL known variants (`local_home` ∪ `fork_home`)
    /// so unrelated edges from conflicting archived or replacement variants never leak into causal
    /// past.
    pub fn deps_of(&mut self, id: EventId) -> Vec<EventId> {
        self.ensure_settled();
        let mut slices: Vec<&[EventId]> = Vec::new();
        if let Some(bucket) = self.local_home.get(&id) {
            match bucket {
                LocalBucket::Unique { deps, .. } => slices.push(deps.as_ref()),
                LocalBucket::Conflict { variants } => {
                    for v in variants {
                        slices.push(v.deps.as_ref());
                    }
                }
            }
        }
        if let Some(fork_variants) = self.fork_home.get(&id) {
            for v in fork_variants {
                slices.push(v.deps.as_ref());
            }
        }
        intersect_dep_slices(&slices)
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
    let slices: Vec<&[EventId]> = variants.iter().map(|v| v.deps.as_ref()).collect();
    intersect_dep_slices(&slices).into_boxed_slice()
}

fn intersect_dep_slices(slices: &[&[EventId]]) -> Vec<EventId> {
    let Some(&first) = slices.first() else {
        return Vec::new();
    };
    let mut common: Vec<EventId> = first.to_vec();
    for &deps in slices.iter().skip(1) {
        common.retain(|dep| deps.binary_search(dep).is_ok());
    }
    common
}
