use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

use super::super::super::ancestry::{BoardAncestry, PlacedKind};
use super::super::super::digest::{StandInFlag, stand_in_content_digest};
use super::super::super::order::breakable_cyclic_stand_ins_from_records;
use super::super::super::state::BoardProjection;
use super::super::scc::{cyclic_ids_from_map, intersect_dep_slices};
use super::{BoardHistoricalGraph, LocalBucket, SettledLocal, merge_bucket_into};
use crate::id::EventId;

pub(in super::super) struct CycleBarriers {
    pub(in super::super) blocked: BTreeSet<EventId>,
    pub(in super::super) cleared_stand_ins: BTreeSet<EventId>,
}

impl CycleBarriers {
    pub(in super::super) fn is_blocked(&self, id: EventId) -> bool {
        self.blocked.contains(&id)
    }
}

struct SettledBuckets {
    deps_map: BTreeMap<EventId, Box<[EventId]>>,
    broken: BTreeSet<EventId>,
    cyclic: BTreeSet<EventId>,
}

/// Settle a coherent snapshot of multi-replica buckets using exact `BoardJournal::replay()`
/// rules: intersect conflict variants, break genuinely breakable cyclic stand-ins, and classify
/// remaining unbreakable/dep-blocked cycles.
fn settle_buckets(
    buckets: &BTreeMap<EventId, LocalBucket>,
    pinned_placed: Option<&BoardAncestry>,
) -> SettledBuckets {
    let mut entries: BTreeMap<EventId, (StandInFlag, Box<[EventId]>)> = BTreeMap::new();
    for (&id, bucket) in buckets {
        let pair = if let Some(placed) = pinned_placed.and_then(|anc| anc.get(id)) {
            let flag = if placed.kind == PlacedKind::StandIn {
                StandInFlag::StandIn
            } else {
                StandInFlag::Normal
            };
            (flag, placed.deps.clone())
        } else {
            (bucket.stand_in_flag(), bucket.settled_deps())
        };
        entries.insert(id, pair);
    }
    let records: Vec<(EventId, StandInFlag, &[EventId])> = entries
        .iter()
        .map(|(&id, (flag, deps))| (id, *flag, deps.as_ref()))
        .collect();
    let broken: BTreeSet<EventId> = breakable_cyclic_stand_ins_from_records(&records)
        .into_iter()
        .collect();
    for &id in &broken {
        if let Some(entry) = entries.get_mut(&id) {
            entry.1 = Box::new([]);
        }
    }
    let deps_map: BTreeMap<EventId, Box<[EventId]>> = entries
        .into_iter()
        .map(|(id, (_, deps))| (id, deps))
        .collect();
    let cyclic = cyclic_ids_from_map(&deps_map);
    SettledBuckets {
        deps_map,
        broken,
        cyclic,
    }
}

impl BoardHistoricalGraph {
    pub fn ensure_settled(&mut self) {
        if self.settled_ready {
            return;
        }
        // Layer 1: settle canonical `local_home` using exact `BoardJournal` intersection rules.
        let local_settled = settle_buckets(&self.local_home, None);
        for (&id, bucket) in &self.local_home {
            let deps = local_settled
                .deps_map
                .get(&id)
                .cloned()
                .unwrap_or_else(|| Box::new([]));
            let (content_digest, stand_in) = match bucket {
                LocalBucket::Unique { content_digest, .. } => {
                    (*content_digest, StandInFlag::Normal)
                }
                LocalBucket::Conflict { variants } => {
                    let raws: Vec<&[u8]> = variants.values().map(|v| v.raw.as_ref()).collect();
                    (stand_in_content_digest(&raws), StandInFlag::StandIn)
                }
            };
            self.settled_cache.insert(
                id,
                SettledLocal {
                    deps,
                    content_digest,
                    stand_in,
                },
            );
        }
        self.local_blocked = local_settled.cyclic;

        // Layer 2: settle each archived fork group independently overlaid on its replica while
        // keeping all untouched sibling replicas and unarchived sibling segments intact.
        self.analyze_fork_groups();

        // Build conservative intersection traversal map across canonical and archived history.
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
        let merged_records: Vec<(EventId, StandInFlag, &[EventId])> = self
            .settled_deps
            .iter()
            .filter(|(id, _)| !self.local_blocked.contains(id))
            .map(|(&id, deps)| {
                let flag = if self.is_historical_stand_in(id) {
                    StandInFlag::StandIn
                } else {
                    StandInFlag::Normal
                };
                (id, flag, deps.as_ref())
            })
            .collect();
        for id in breakable_cyclic_stand_ins_from_records(&merged_records) {
            self.settled_deps.insert(id, Box::new([]));
            self.cleared_stand_ins.insert(id);
        }
        self.merged_blocked = cyclic_ids_from_map(&self.settled_deps);
        self.settled_ready = true;
    }

    fn analyze_fork_groups(&mut self) {
        if self.fork_groups.is_empty() {
            return;
        }
        for (&(fork_rep, _), group_buckets) in &self.fork_groups {
            if group_buckets.is_empty() {
                continue;
            }
            let mut overlay: BTreeMap<EventId, LocalBucket> = BTreeMap::new();
            for (&rep, rep_buckets) in &self.local_by_replica {
                for (&id, bucket) in rep_buckets {
                    if rep == fork_rep && group_buckets.contains_key(&id) {
                        continue;
                    }
                    merge_bucket_into(&mut overlay, id, bucket);
                }
            }
            for (&id, bucket) in group_buckets {
                merge_bucket_into(&mut overlay, id, bucket);
            }
            let settled = settle_buckets(&overlay, None);
            self.cleared_stand_ins.extend(settled.broken);
            self.archive_blocked.extend(settled.cyclic);
        }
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

    /// Layer 3: combine local, per-archive, and actual post-merge cycle barriers without ever
    /// poisoning verified surviving nodes, then check traversed pre-merge edges against freshly
    /// fetched remote-only edges so Run 1 matches post-crash Run 2.
    pub(in super::super) fn cycle_barriers_for(
        &mut self,
        surviving: &BoardProjection,
    ) -> CycleBarriers {
        self.ensure_settled();
        let mut barriers = CycleBarriers {
            blocked: self.local_blocked.clone(),
            cleared_stand_ins: BTreeSet::new(),
        };
        let historical_blocked: Vec<EventId> = self
            .archive_blocked
            .union(&self.merged_blocked)
            .copied()
            .collect();
        for id in historical_blocked {
            if !self.is_verified_surviving(id, surviving) {
                barriers.blocked.insert(id);
            }
        }
        let raw_cleared: Vec<EventId> = self.cleared_stand_ins.iter().copied().collect();
        for id in raw_cleared {
            if !self.is_verified_surviving(id, surviving) {
                barriers.cleared_stand_ins.insert(id);
            }
        }
        if self.post_merge_home.is_empty() && self.remote_by_replica.is_empty() {
            return barriers;
        }

        let post_buckets = self.build_post_merge_buckets();
        let post_settled = settle_buckets(&post_buckets, Some(surviving.ancestry()));
        for id in post_settled.cyclic {
            if !self.is_verified_surviving(id, surviving) {
                barriers.blocked.insert(id);
            }
        }
        for id in post_settled.broken {
            if !self.is_verified_surviving(id, surviving) {
                barriers.cleared_stand_ins.insert(id);
            }
        }

        let mut traversed_post_deps: BTreeMap<EventId, Box<[EventId]>> = BTreeMap::new();
        for &id in self.settled_deps.keys() {
            let deps = self
                .traversable_deps(id, surviving, &barriers)
                .into_owned()
                .into_boxed_slice();
            traversed_post_deps.insert(id, deps);
        }
        for (id, deps) in post_settled.deps_map {
            traversed_post_deps.entry(id).or_insert(deps);
        }
        for id in cyclic_ids_from_map(&traversed_post_deps) {
            if !self.is_verified_surviving(id, surviving) {
                barriers.blocked.insert(id);
            }
        }
        barriers
    }

    fn build_post_merge_buckets(&self) -> BTreeMap<EventId, LocalBucket> {
        let mut post_buckets: BTreeMap<EventId, LocalBucket> = BTreeMap::new();
        if !self.post_merge_home.is_empty() {
            for (&id, bucket) in &self.post_merge_home {
                post_buckets.insert(id, bucket.clone());
            }
            for (&id, bucket) in &self.local_home {
                post_buckets.entry(id).or_insert_with(|| bucket.clone());
            }
            return post_buckets;
        }
        for (&rep, rep_buckets) in &self.local_by_replica {
            let remote_rep = self.remote_by_replica.get(&rep);
            for (&id, bucket) in rep_buckets {
                if remote_rep.is_some_and(|r| r.contains_key(&id)) {
                    continue;
                }
                merge_bucket_into(&mut post_buckets, id, bucket);
            }
        }
        for rep_buckets in self.remote_by_replica.values() {
            for (&id, bucket) in rep_buckets {
                merge_bucket_into(&mut post_buckets, id, bucket);
            }
        }
        post_buckets
    }

    /// Unified causal-traversal edge accessor. Treats every blocked/post-merge cycle node and
    /// unverified broken stand-in as a hard barrier, and clamps surviving stand-ins to placed deps.
    pub(in super::super) fn traversable_deps<'a>(
        &'a self,
        id: EventId,
        surviving: &BoardProjection,
        barriers: &CycleBarriers,
    ) -> Cow<'a, [EventId]> {
        if self.local_blocked.contains(&id)
            || barriers.blocked.contains(&id)
            || barriers.cleared_stand_ins.contains(&id)
        {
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
}
