use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

use super::super::super::ancestry::PlacedKind;
use super::super::super::digest::{StandInFlag, stand_in_content_digest};
use super::super::super::order::breakable_cyclic_stand_ins_from_records;
use super::super::super::state::BoardProjection;
use super::super::scc::{cyclic_ids_from_map, intersect_dep_slices};
use super::{BoardHistoricalGraph, LocalBucket, SettledLocal};
use crate::id::EventId;

impl BoardHistoricalGraph {
    pub fn ensure_settled(&mut self) {
        if self.settled_ready {
            return;
        }
        // Layer 1: settle canonical `local_home` using exact `BoardJournal` intersection semantics.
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
            self.pre_break_deps.insert(id, settled.deps.clone());
            self.settled_cache.insert(id, settled);
        }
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
        let local_deps_map: BTreeMap<EventId, Box<[EventId]>> = self
            .settled_cache
            .iter()
            .map(|(&id, rec)| (id, rec.deps.clone()))
            .collect();
        let mut blocked_cyclic = cyclic_ids_from_map(&local_deps_map);

        // Layer 2: reconstruct the pre-fork settled snapshot before intersecting across forks, so
        // pre-commit crashes that archived pure-Unique or dep-blocked stand-in cycles stay blocked
        // without ever unioning `LocalBucket::Conflict` variants.
        if !self.fork_home.is_empty() {
            self.analyze_fork_snapshot(&mut blocked_cyclic);
        }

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
            .filter(|(id, _)| !blocked_cyclic.contains(id))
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
            self.fork_cleared_stand_ins.insert(id);
        }
        blocked_cyclic.extend(cyclic_ids_from_map(&self.settled_deps));
        self.blocked_cyclic = blocked_cyclic;
        self.settled_ready = true;
    }

    fn analyze_fork_snapshot(&mut self, blocked_cyclic: &mut BTreeSet<EventId>) {
        let mut snapshot: BTreeMap<EventId, (StandInFlag, Box<[EventId]>)> = BTreeMap::new();
        let all_ids: BTreeSet<EventId> = self
            .local_home
            .keys()
            .chain(self.fork_home.keys())
            .copied()
            .collect();
        for id in all_ids {
            if blocked_cyclic.contains(&id) {
                continue;
            }
            let use_fork = self.fork_home.contains_key(&id)
                && self
                    .settled_cache
                    .get(&id)
                    .is_none_or(|settled| !self.fork_variants_compatible(id, settled));
            if use_fork && let Some(fork_variants) = self.fork_home.get(&id) {
                let slices: Vec<&[EventId]> =
                    fork_variants.values().map(|v| v.deps.as_ref()).collect();
                let deps = intersect_dep_slices(&slices).into_boxed_slice();
                let flag = if fork_variants.len() > 1 {
                    StandInFlag::StandIn
                } else {
                    StandInFlag::Normal
                };
                snapshot.insert(id, (flag, deps));
            } else if let Some(settled) = self.settled_cache.get(&id) {
                let deps = self
                    .pre_break_deps
                    .get(&id)
                    .cloned()
                    .unwrap_or_else(|| settled.deps.clone());
                snapshot.insert(id, (settled.stand_in, deps));
            }
        }
        let records: Vec<(EventId, StandInFlag, &[EventId])> = snapshot
            .iter()
            .map(|(&id, (flag, deps))| (id, *flag, deps.as_ref()))
            .collect();
        for id in breakable_cyclic_stand_ins_from_records(&records) {
            if let Some(entry) = snapshot.get_mut(&id) {
                entry.1 = Box::new([]);
            }
            self.fork_cleared_stand_ins.insert(id);
        }
        let fork_deps: BTreeMap<EventId, Box<[EventId]>> = snapshot
            .into_iter()
            .map(|(id, (_, deps))| (id, deps))
            .collect();
        blocked_cyclic.extend(cyclic_ids_from_map(&fork_deps));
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

    /// Layer 3: compute blocked cycle barriers incorporating the actual post-merge canonical
    /// journal (`post_merge_home` when recorded, else `remote_home` + canonical `settled_cache`)
    /// plus historical archived connectors without reading intersected/cleared `settled_deps`.
    pub(in super::super) fn blocked_cyclic_ids_for(
        &mut self,
        surviving: &BoardProjection,
    ) -> BTreeSet<EventId> {
        self.ensure_settled();
        let mut blocked = self.blocked_cyclic.clone();
        if self.post_merge_home.is_empty() && self.remote_home.is_empty() {
            return blocked;
        }

        let all_ids: BTreeSet<EventId> = self
            .post_merge_home
            .keys()
            .chain(self.settled_cache.keys())
            .chain(self.fork_home.keys())
            .chain(self.remote_home.keys())
            .copied()
            .collect();
        let mut post_deps: BTreeMap<EventId, Box<[EventId]>> = BTreeMap::new();
        for id in all_ids {
            let deps = if let Some(placed) = surviving.ancestry().get(id) {
                placed.deps.clone()
            } else if let Some(bucket) = self.post_merge_home.get(&id) {
                bucket.settled_deps()
            } else if self.post_merge_home.is_empty()
                && let Some(variants) = self.remote_home.get(&id)
            {
                let slices: Vec<&[EventId]> = variants.values().map(|v| v.deps.as_ref()).collect();
                intersect_dep_slices(&slices).into_boxed_slice()
            } else if let Some(settled) = self.settled_cache.get(&id) {
                settled.deps.clone()
            } else if let Some(variants) = self.fork_home.get(&id) {
                let slices: Vec<&[EventId]> = variants.values().map(|v| v.deps.as_ref()).collect();
                intersect_dep_slices(&slices).into_boxed_slice()
            } else {
                Box::new([])
            };
            post_deps.insert(id, deps);
        }
        for id in cyclic_ids_from_map(&post_deps) {
            if !surviving.ancestry().contains(id) {
                blocked.insert(id);
            }
        }
        blocked
    }

    /// Unified causal-traversal edge accessor. Treats every blocked/post-merge cycle node as a
    /// hard barrier, blocks stand-ins broken during fork snapshot analysis, and clamps surviving
    /// stand-ins to their surviving placed deps.
    pub(in super::super) fn traversable_deps<'a>(
        &'a self,
        id: EventId,
        surviving: &BoardProjection,
        cyclic: &BTreeSet<EventId>,
    ) -> Cow<'a, [EventId]> {
        if self.blocked_cyclic.contains(&id)
            || cyclic.contains(&id)
            || self.fork_cleared_stand_ins.contains(&id)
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
