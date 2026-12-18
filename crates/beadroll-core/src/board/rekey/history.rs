use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

use super::super::ancestry::PlacedKind;
use super::super::digest::{
    Digest128, StandInFlag, compute_ancestry_digest, normal_content_digest, stand_in_content_digest,
};
use super::super::order::breakable_cyclic_stand_ins_from_records;
use super::super::parse::{ParsedLine, parse_board_line};
use super::super::state::BoardProjection;
use super::scc::{cyclic_ids_from_map, intersect_dep_slices, reaches_in_settled};
use crate::id::{EventId, ReplicaId};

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
    fork_home: BTreeMap<EventId, BTreeMap<[u8; 32], ForkVariant>>,
    remote_home: BTreeMap<EventId, BTreeMap<[u8; 32], RemoteVariant>>,
    settled_cache: BTreeMap<EventId, SettledLocal>,
    settled_deps: BTreeMap<EventId, Box<[EventId]>>,
    blocked_cyclic: BTreeSet<EventId>,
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
                }
                LocalBucket::Conflict { variants } => {
                    variants
                        .entry(content_digest)
                        .or_insert(ConflictVariant { raw, deps });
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
        if entries.contains_key(&digest) {
            return;
        }
        entries.insert(digest, ForkVariant { deps: record.deps });
        self.invalidate_caches();
    }

    /// Record freshly fetched remote home records strictly for conflict and byte-identical
    /// deduplication checks; remote deps are never mixed into local historical `deps_slice`.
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
        let entries = self.remote_home.entry(record.id).or_default();
        entries.entry(digest).or_insert_with(|| RemoteVariant {
            raw: record.raw.into_boxed_slice(),
        });
    }

    fn invalidate_caches(&mut self) {
        self.settled_cache.clear();
        self.settled_deps.clear();
        self.blocked_cyclic.clear();
        self.settled_ready = false;
        self.verified_memo.clear();
        self.verified_history_digest = None;
    }

    pub fn contains_id(&self, id: EventId) -> bool {
        self.local_home.contains_key(&id)
            || self.fork_home.contains_key(&id)
            || self.remote_home.contains_key(&id)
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

    pub fn ensure_settled(&mut self) {
        if self.settled_ready {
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
                    let slices: Vec<&[EventId]> =
                        variants.values().map(|v| v.deps.as_ref()).collect();
                    let deps = intersect_dep_slices(&slices).into_boxed_slice();
                    let raws: Vec<&[u8]> = variants.values().map(|v| v.raw.as_ref()).collect();
                    let content_digest = stand_in_content_digest(&raws);
                    SettledLocal {
                        deps,
                        content_digest,
                        stand_in: StandInFlag::StandIn,
                    }
                }
            };
            self.settled_cache.insert(id, settled);
        }
        // Mirror `order::order_settled`: clear deps on breakable cyclic stand-ins in `local_home`.
        let local_records: Vec<(EventId, StandInFlag, &[EventId])> = self
            .settled_cache
            .iter()
            .map(|(&id, rec)| (id, rec.stand_in, rec.deps.as_ref()))
            .collect();
        for id in breakable_cyclic_stand_ins_from_records(&local_records) {
            if let Some(rec) = self.settled_cache.get_mut(&id) {
                rec.deps = Box::new([]);
            }
        }
        // Record unbreakable and dep-blocked cycles BEFORE fork intersection can erase edges.
        let local_deps_map: BTreeMap<EventId, Box<[EventId]>> = self
            .settled_cache
            .iter()
            .map(|(&id, rec)| (id, rec.deps.clone()))
            .collect();
        let mut blocked_cyclic = cyclic_ids_from_map(&local_deps_map);

        let all_ids: BTreeSet<EventId> = self
            .local_home
            .keys()
            .chain(self.fork_home.keys())
            .copied()
            .collect();
        for id in all_ids {
            let mut slices: Vec<&[EventId]> = Vec::new();
            if let Some(settled) = self.settled_cache.get(&id) {
                slices.push(settled.deps.as_ref());
            }
            if let Some(fork_variants) = self.fork_home.get(&id) {
                for v in fork_variants.values() {
                    slices.push(v.deps.as_ref());
                }
            }
            self.settled_deps
                .insert(id, intersect_dep_slices(&slices).into_boxed_slice());
        }
        // Break only genuinely breakable cyclic stand-ins in the merged graph (never nodes
        // already blocked in `local_home` and never unbreakable or dep-blocked cycles).
        let merged_records: Vec<(EventId, StandInFlag, &[EventId])> = self
            .settled_deps
            .iter()
            .map(|(&id, deps)| {
                let flag = if !blocked_cyclic.contains(&id) && self.is_historical_stand_in(id) {
                    StandInFlag::StandIn
                } else {
                    StandInFlag::Normal
                };
                (id, flag, deps.as_ref())
            })
            .collect();
        for id in breakable_cyclic_stand_ins_from_records(&merged_records) {
            self.settled_deps.insert(id, Box::new([]));
        }
        blocked_cyclic.extend(cyclic_ids_from_map(&self.settled_deps));
        self.blocked_cyclic = blocked_cyclic;
        self.settled_ready = true;
    }

    fn is_historical_stand_in(&self, id: EventId) -> bool {
        match self.local_home.get(&id) {
            Some(LocalBucket::Conflict { .. }) => true,
            Some(LocalBucket::Unique { content_digest, .. }) => self
                .fork_home
                .get(&id)
                .is_some_and(|variants| variants.keys().any(|&digest| digest != *content_digest)),
            None => self
                .fork_home
                .get(&id)
                .is_some_and(|variants| variants.len() > 1),
        }
    }

    pub(super) fn blocked_cyclic_ids(&mut self) -> BTreeSet<EventId> {
        self.ensure_settled();
        self.blocked_cyclic.clone()
    }

    /// Unified causal-traversal edge accessor shared by linear selection, DAG construction,
    /// viability, past collection, and surviving-base collection. Treats every blocked/unbreakable
    /// cycle node as a hard barrier and clamps surviving stand-ins to their surviving placed deps.
    pub(super) fn traversable_deps<'a>(
        &'a self,
        id: EventId,
        surviving: &BoardProjection,
    ) -> Cow<'a, [EventId]> {
        if self.blocked_cyclic.contains(&id) {
            return Cow::Borrowed(&[]);
        }
        let raw = self.settled_deps.get(&id).map_or(&[][..], Box::as_ref);
        if let Some(placed) = surviving.ancestry().get(id)
            && placed.kind == PlacedKind::StandIn
        {
            if placed.deps.is_empty() {
                return Cow::Borrowed(&[]);
            }
            if raw == placed.deps.as_ref() {
                return Cow::Borrowed(raw);
            }
            return Cow::Owned(
                raw.iter()
                    .copied()
                    .filter(|dep| placed.deps.binary_search(dep).is_ok())
                    .collect(),
            );
        }
        Cow::Borrowed(raw)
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

    fn fork_variants_compatible(&self, id: EventId, settled: &SettledLocal) -> bool {
        let Some(fork_variants) = self.fork_home.get(&id) else {
            return true;
        };
        match self.local_home.get(&id) {
            Some(LocalBucket::Conflict { variants }) => fork_variants.iter().all(|(digest, fv)| {
                variants
                    .get(digest)
                    .is_some_and(|cv| cv.deps.as_ref() == fv.deps.as_ref())
            }),
            _ => fork_variants.iter().all(|(&digest, fv)| {
                digest == settled.content_digest && fv.deps.as_ref() == settled.deps.as_ref()
            }),
        }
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
            if expected_stand_in != actual_stand_in
                || settled.deps.as_ref() != placed.deps.as_ref()
                || !self.fork_variants_compatible(id, settled)
            {
                return VerifyMemo::Unverified;
            }
            let expected =
                compute_ancestry_digest(&settled.content_digest, &dep_digests, settled.stand_in);
            return if expected == placed.ancestry_digest {
                VerifyMemo::Verified
            } else {
                VerifyMemo::Unverified
            };
        }

        if let Some(fork_variants) = self.fork_home.get(&id)
            && fork_variants.len() == 1
            && let Some((&digest, only)) = fork_variants.iter().next()
        {
            if placed.kind == PlacedKind::StandIn || only.deps.as_ref() != placed.deps.as_ref() {
                return VerifyMemo::Unverified;
            }
            let expected = compute_ancestry_digest(&digest, &dep_digests, StandInFlag::Normal);
            return if expected == placed.ancestry_digest {
                VerifyMemo::Verified
            } else {
                VerifyMemo::Unverified
            };
        }

        VerifyMemo::Unverified
    }

    pub fn reaches(&mut self, descendant: EventId, ancestor: EventId) -> bool {
        self.ensure_settled();
        reaches_in_settled(
            &self.settled_deps,
            &self.blocked_cyclic,
            descendant,
            ancestor,
        )
    }
}
