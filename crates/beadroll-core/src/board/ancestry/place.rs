use super::super::digest::{StandInFlag, compute_ancestry_digest};
use super::clock::{
    CachedJoin, ChainBook, ClockScratch, MAX_PATCH_LEN, PATCH_MIN_BASE_LEN, hash_clock_slice,
    merge_iter, normalize_overlay, raise_clock, reached_in_clock, reached_layered,
};
use super::{BoardAncestry, BoardChainId, BoardSetId, PlacedEvent, PlacedKind};
use crate::id::{EventId, ReplicaId};

const POSITIONS_GROWTH: usize = 1 << 12;

impl BoardAncestry {
    pub(crate) fn place_event(
        &mut self,
        id: EventId,
        replica: Option<ReplicaId>,
        deps: Box<[EventId]>,
        content_digest: [u8; 32],
        kind: PlacedKind,
        scratch: &mut ClockScratch,
    ) {
        let mut dep_digests = Vec::with_capacity(deps.len());
        for &dep_id in &deps {
            if let Some(dep) = self.events.get(&dep_id) {
                dep_digests.push(dep.ancestry_digest);
            }
        }
        dep_digests.sort_unstable();
        let stand_in_flag = if kind == PlacedKind::StandIn {
            StandInFlag::StandIn
        } else {
            StandInFlag::Normal
        };
        let ancestry_digest = compute_ancestry_digest(&content_digest, &dep_digests, stand_in_flag);

        let (chain, pos, clock_set, clock_start, patch_start, patch_len) = if let Some(cached) =
            (deps.len() >= 2)
                .then(|| scratch.chains.join_cache.get(deps.as_ref()).cloned())
                .flatten()
        {
            self.place_from_cached_join(&cached, &deps, replica, scratch)
        } else if let Some(placed) = self.try_place_layered(&deps, replica, scratch) {
            placed
        } else {
            self.place_full(&deps, replica, scratch)
        };

        self.events.insert(
            id,
            PlacedEvent {
                replica,
                deps,
                chain,
                pos,
                clock_set,
                clock_start,
                patch_start,
                patch_len,
                ancestry_digest,
                kind,
            },
        );
    }

    fn place_from_cached_join(
        &mut self,
        cached: &CachedJoin,
        deps: &[EventId],
        replica: Option<ReplicaId>,
        scratch: &mut ClockScratch,
    ) -> (BoardChainId, u32, BoardSetId, usize, usize, u16) {
        let (b_set, b_start) = cached.base_ref;
        scratch.patch.clear();
        scratch.patch.extend_from_slice(&cached.patch);
        let dep_chains: Vec<BoardChainId> = deps
            .iter()
            .filter_map(|id| self.events.get(id).map(|dep| dep.chain))
            .collect();
        let (chain, pos) = self.assign_chain(
            Some((b_set, b_start)),
            &scratch.patch,
            &dep_chains,
            replica,
            &mut scratch.chains,
        );
        if let Ok(idx) = scratch.patch.binary_search_by_key(&chain, |(c, _)| *c) {
            scratch.patch.remove(idx);
        }
        let hints: &[(usize, u16)] = match &cached.stored_patch {
            Some(pair) => std::slice::from_ref(pair),
            None => &[],
        };
        let (patch_start, patch_len) = self.store_patch(&scratch.patch, hints);
        (chain, pos, b_set, b_start, patch_start, patch_len)
    }

    fn try_place_layered(
        &mut self,
        deps: &[EventId],
        replica: Option<ReplicaId>,
        scratch: &mut ClockScratch,
    ) -> Option<(BoardChainId, u32, BoardSetId, usize, usize, u16)> {
        let (best_id, b_set, b_start, b_len) = self.pick_best_base_dep(deps)?;
        let base = self.base_view(b_set, b_start);

        scratch.patch.clear();
        let mut dep_chains = Vec::with_capacity(deps.len());
        let mut same_base_patches = Vec::new();
        for &dep_id in deps {
            let Some(dep) = self.events.get(&dep_id) else {
                continue;
            };
            dep_chains.push(dep.chain);
            if dep_id != best_id && self.reaches(best_id, dep_id) {
                continue;
            }
            let view = self.clock_view(dep);
            if (dep.clock_set, dep.clock_start) == (b_set, b_start) {
                if dep.patch_len > 0 {
                    same_base_patches.push((dep.patch_start, dep.patch_len));
                    merge_iter(&mut scratch.patch, view.patch_entries(), &mut scratch.spare);
                    if scratch.patch.len() > MAX_PATCH_LEN + 1 {
                        return None;
                    }
                }
            } else {
                for (c, p) in view.entries() {
                    if base.reached(c).is_none_or(|bp| p > bp) {
                        raise_clock(&mut scratch.patch, c, p);
                        if scratch.patch.len() > MAX_PATCH_LEN + 1 {
                            return None;
                        }
                    }
                }
            }
            if base.reached(dep.chain).is_none_or(|bp| dep.pos > bp) {
                raise_clock(&mut scratch.patch, dep.chain, dep.pos);
                if scratch.patch.len() > MAX_PATCH_LEN + 1 {
                    return None;
                }
            }
        }

        normalize_overlay(base, &mut scratch.patch);
        let max_before_strip = MAX_PATCH_LEN + 1;
        if scratch.patch.len() > max_before_strip
            || scratch.patch.len().saturating_sub(1).saturating_mul(8) > b_len
        {
            return None;
        }
        let unstripped: Option<Box<[(BoardChainId, u32)]>> =
            (deps.len() >= 2).then(|| scratch.patch.as_slice().into());
        let (chain, pos) = self.assign_chain(
            Some((b_set, b_start)),
            &scratch.patch,
            &dep_chains,
            replica,
            &mut scratch.chains,
        );
        if let Ok(idx) = scratch.patch.binary_search_by_key(&chain, |(c, _)| *c) {
            scratch.patch.remove(idx);
        }
        if scratch.patch.len() <= MAX_PATCH_LEN && scratch.patch.len().saturating_mul(8) <= b_len {
            let (patch_start, patch_len) = self.store_patch(&scratch.patch, &same_base_patches);
            if let Some(raw_patch) = unstripped
                && raw_patch.len() <= MAX_PATCH_LEN
                && raw_patch.len().saturating_mul(8) <= b_len
            {
                let stored_patch =
                    (raw_patch.len() == scratch.patch.len()).then_some((patch_start, patch_len));
                scratch.chains.join_cache.insert(
                    deps.to_vec().into_boxed_slice(),
                    CachedJoin {
                        base_ref: (b_set, b_start),
                        patch: raw_patch,
                        stored_patch,
                    },
                );
            }
            Some((chain, pos, b_set, b_start, patch_start, patch_len))
        } else {
            let (clock_set, clock_start) = self.flatten_layered_overflow(
                deps,
                (b_set, b_start),
                unstripped.as_deref(),
                scratch,
            );
            Some((chain, pos, clock_set, clock_start, 0, 0))
        }
    }

    fn flatten_layered_overflow(
        &mut self,
        deps: &[EventId],
        base_ref: (BoardSetId, usize),
        unstripped: Option<&[(BoardChainId, u32)]>,
        scratch: &mut ClockScratch,
    ) -> (BoardSetId, usize) {
        // Exceeded threshold because `chain` was not in `scratch.patch`; flatten directly
        // using the already-assigned `(chain, pos)` without re-entering `assign_chain`.
        scratch.clock.clear();
        scratch
            .clock
            .extend(self.base_view(base_ref.0, base_ref.1).entries());
        let overlay = unstripped.unwrap_or(&scratch.patch);
        merge_iter(
            &mut scratch.clock,
            overlay.iter().copied(),
            &mut scratch.spare,
        );
        let (clock_set, clock_start) =
            self.store_full_clock(&scratch.clock, &[base_ref], &mut scratch.chains);
        if deps.len() >= 2 {
            scratch.chains.join_cache.insert(
                deps.to_vec().into_boxed_slice(),
                CachedJoin {
                    base_ref: (clock_set, clock_start),
                    patch: Box::new([]),
                    stored_patch: None,
                },
            );
        }
        (clock_set, clock_start)
    }

    fn pick_best_base_dep(&self, deps: &[EventId]) -> Option<(EventId, BoardSetId, usize, usize)> {
        let mut best: Option<(EventId, BoardSetId, usize, usize)> = None;
        for &dep_id in deps {
            let Some(dep) = self.events.get(&dep_id) else {
                continue;
            };
            let len = self.base_view(dep.clock_set, dep.clock_start).len();
            if best.is_none_or(|(_, _, _, best_len)| len > best_len) {
                best = Some((dep_id, dep.clock_set, dep.clock_start, len));
            }
        }
        let found = best?;
        (found.3 >= PATCH_MIN_BASE_LEN).then_some(found)
    }

    fn place_full(
        &mut self,
        deps: &[EventId],
        replica: Option<ReplicaId>,
        scratch: &mut ClockScratch,
    ) -> (BoardChainId, u32, BoardSetId, usize, usize, u16) {
        self.gather_full_clock(deps, scratch);
        let mut dep_chains = Vec::with_capacity(deps.len());
        let mut dep_full_clocks = Vec::with_capacity(deps.len());
        for &dep_id in deps {
            if let Some(dep) = self.events.get(&dep_id) {
                dep_chains.push(dep.chain);
                if dep.patch_len == 0 {
                    dep_full_clocks.push((dep.clock_set, dep.clock_start));
                }
            }
        }
        let (chain, pos) = self.assign_chain(
            None,
            &scratch.clock,
            &dep_chains,
            replica,
            &mut scratch.chains,
        );
        // Strip own_chain only for small clocks so linear 1-chain runs allocate 0 positions.
        // Wide bases keep own_chain (strictly < pos, masked by ClockView) so concurrent
        // siblings and ladders with identical dep joins share the exact same base slice.
        let keep_for_sharing = scratch.clock.len() >= PATCH_MIN_BASE_LEN;
        if !keep_for_sharing
            && let Ok(idx) = scratch.clock.binary_search_by_key(&chain, |(c, _)| *c)
        {
            scratch.clock.remove(idx);
        }
        let (clock_set, clock_start) =
            self.store_full_clock(&scratch.clock, &dep_full_clocks, &mut scratch.chains);
        if keep_for_sharing && deps.len() >= 2 {
            scratch.chains.join_cache.insert(
                deps.to_vec().into_boxed_slice(),
                CachedJoin {
                    base_ref: (clock_set, clock_start),
                    patch: Box::new([]),
                    stored_patch: None,
                },
            );
        }
        (chain, pos, clock_set, clock_start, 0, 0)
    }

    fn store_patch(
        &mut self,
        patch: &[(BoardChainId, u32)],
        dep_patches: &[(usize, u16)],
    ) -> (usize, u16) {
        if patch.is_empty() {
            return (0, 0);
        }
        for &(start, len) in dep_patches {
            if usize::from(len) != patch.len() {
                continue;
            }
            let end = start.saturating_add(usize::from(len));
            if let (Some(chains), Some(positions)) = (
                self.patch_chains.get(start..end),
                self.patch_positions.get(start..end),
            ) && chains
                .iter()
                .copied()
                .zip(positions.iter().copied())
                .eq(patch.iter().copied())
            {
                return (start, len);
            }
        }
        let start = self.patch_chains.len();
        self.patch_chains.extend(patch.iter().map(|&(c, _)| c));
        self.patch_positions.extend(patch.iter().map(|&(_, p)| p));
        (start, u16::try_from(patch.len()).unwrap_or(u16::MAX))
    }

    fn store_full_clock(
        &mut self,
        clock: &[(BoardChainId, u32)],
        dep_clocks: &[(BoardSetId, usize)],
        book: &mut ChainBook,
    ) -> (BoardSetId, usize) {
        if clock.is_empty() {
            let (idx, _) = self.sets.insert_full(Box::new([]));
            return (BoardSetId::from_index(idx), 0);
        }
        for &(set_id, start) in dep_clocks {
            if self
                .base_view(set_id, start)
                .entries()
                .eq(clock.iter().copied())
            {
                return (set_id, start);
            }
        }
        let hash = (clock.len() >= PATCH_MIN_BASE_LEN).then(|| hash_clock_slice(clock));
        if let Some(h) = hash
            && let Some(bucket) = book.full_bases.get(&h)
            && let Some(&existing) = bucket.iter().find(|&&(set_id, start)| {
                self.base_view(set_id, start)
                    .entries()
                    .eq(clock.iter().copied())
            })
        {
            return existing;
        }
        let chains_iter = clock.iter().map(|(c, _)| *c);
        let reused_set = dep_clocks.iter().map(|&(set_id, _)| set_id).find(|set_id| {
            self.sets
                .get_index(set_id.index())
                .is_some_and(|existing| existing.iter().copied().eq(chains_iter.clone()))
        });
        let set_id = reused_set.unwrap_or_else(|| {
            let boxed: Box<[BoardChainId]> = chains_iter.collect();
            BoardSetId::from_index(self.sets.insert_full(boxed).0)
        });
        let start = self.positions.len();
        if self.positions.capacity() - start < clock.len() {
            let more = clock.len().max(start / 8).max(POSITIONS_GROWTH);
            self.positions.reserve_exact(more);
        }
        self.positions.extend(clock.iter().map(|(_, pos)| *pos));
        if let Some(h) = hash {
            book.full_bases.entry(h).or_default().push((set_id, start));
        }
        (set_id, start)
    }

    fn assign_chain(
        &mut self,
        base_ref: Option<(BoardSetId, usize)>,
        overlay: &[(BoardChainId, u32)],
        dep_chains: &[BoardChainId],
        replica: Option<ReplicaId>,
        book: &mut ChainBook,
    ) -> (BoardChainId, u32) {
        let base = base_ref.map(|(s, st)| self.base_view(s, st));
        let extends = |c: BoardChainId| -> bool {
            let len = self.chain_lengths.get(c.index()).copied().unwrap_or(0);
            if len == 0 {
                return false;
            }
            let reached = match base {
                Some(b) => reached_layered(b, overlay, c),
                None => reached_in_clock(overlay, c),
            };
            reached == Some(len - 1)
        };

        let reusable = match replica {
            Some(rep) => book
                .last_chain
                .get(&rep)
                .copied()
                .filter(|&c| extends(c))
                .or_else(|| {
                    dep_chains
                        .iter()
                        .copied()
                        .chain(overlay.iter().map(|&(c, _)| c))
                        .find(|&c| {
                            book.chain_owners.get(c.index()) == Some(&Some(rep)) && extends(c)
                        })
                })
                .or_else(|| {
                    dep_chains
                        .iter()
                        .copied()
                        .chain(overlay.iter().map(|&(c, _)| c))
                        .find(|&c| {
                            book.chain_owners
                                .get(c.index())
                                .is_some_and(Option::is_some)
                                && extends(c)
                        })
                }),
            None => dep_chains
                .iter()
                .copied()
                .chain(overlay.iter().map(|&(c, _)| c))
                .find(|&c| book.chain_owners.get(c.index()) == Some(&None) && extends(c)),
        };

        if let Some(chain) = reusable
            && let Some(length) = self.chain_lengths.get_mut(chain.index())
        {
            let pos = *length;
            *length = length.saturating_add(1);
            if let Some(rep) = replica {
                book.last_chain.insert(rep, chain);
            }
            return (chain, pos);
        }

        let chain = BoardChainId::from_index(self.chain_lengths.len());
        self.chain_lengths.push(1);
        book.chain_owners.push(replica);
        if let Some(rep) = replica {
            book.last_chain.insert(rep, chain);
        }
        (chain, 0)
    }
}
