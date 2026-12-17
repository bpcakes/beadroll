use indexmap::{IndexMap, IndexSet};

use super::super::ancestry::{
    BaseView, BoardAncestry, BoardChainId, BoardSetId, ClockScratch, ClockView, MAX_PATCH_LEN,
    PlacedEvent, PlacedKind, merge_iter, normalize_overlay, raise_clock, reached_in_clock,
    reached_layered,
};
use super::super::grammar::BOARD_MAX_DEPS;
use super::{read_digest128, read_replica, strictly_ascending, write_digest128, write_replica};
use crate::id::EventId;
use crate::projection::codec::{Reader, Unreadable, Writer};
use crate::time::MAX_MILLIS;

pub(super) fn write_ancestry(w: &mut Writer, ancestry: &BoardAncestry) {
    w.count(ancestry.chain_lengths.len());
    for &len in &ancestry.chain_lengths {
        w.number(u64::from(len));
    }

    w.count(ancestry.sets.len());
    for set in &ancestry.sets {
        w.count(set.len());
        for &chain in set.iter() {
            w.number(u64::from(chain.as_u32()));
        }
    }

    w.count(ancestry.positions.len());
    for &pos in &ancestry.positions {
        w.number(u64::from(pos));
    }

    w.count(ancestry.patch_chains.len());
    for (&chain, &pos) in ancestry
        .patch_chains
        .iter()
        .zip(ancestry.patch_positions.iter())
    {
        w.number(u64::from(chain.as_u32()));
        w.number(u64::from(pos));
    }

    w.count(ancestry.events.len());
    for (&id, node) in &ancestry.events {
        w.id(id);
        match node.replica {
            None => w.byte(0),
            Some(rep) => {
                w.byte(1);
                write_replica(w, rep);
            }
        }
        w.ids(node.deps.iter());
        w.number(u64::from(node.chain.as_u32()));
        w.number(u64::from(node.pos));
        w.number(u64::from(node.clock_set.as_u32()));
        w.count(node.clock_start);
        w.count(node.patch_start);
        w.number(u64::from(node.patch_len));
        write_digest128(w, node.ancestry_digest);
        match node.kind {
            PlacedKind::Applied => w.byte(0),
            PlacedKind::Checkpoint => w.byte(1),
            PlacedKind::StandIn => w.byte(2),
            PlacedKind::Flaw { target } => {
                w.byte(3);
                w.optional_id(target);
            }
        }
    }

    w.ids(ancestry.placed_frontier.iter());
}

pub(super) fn read_ancestry(r: &mut Reader<'_>) -> Result<BoardAncestry, Unreadable> {
    let chain_count = r.count()?;
    let mut chain_lengths = Vec::with_capacity(chain_count.min(8));
    for _ in 0..chain_count {
        let len = r.small()?;
        if len == 0 {
            return Err(Unreadable("empty board chain"));
        }
        chain_lengths.push(len);
    }

    let set_count = r.count()?;
    let mut sets = IndexSet::with_capacity(set_count.min(8));
    for _ in 0..set_count {
        let len = r.count()?;
        let mut chains = Vec::with_capacity(len.min(8));
        for _ in 0..len {
            let chain = BoardChainId::from_raw(r.small()?);
            if chain.index() >= chain_lengths.len() {
                return Err(Unreadable("board chain set"));
            }
            if chains.last().is_some_and(|prev| *prev >= chain) {
                return Err(Unreadable("unsorted board chain set"));
            }
            chains.push(chain);
        }
        if !sets.insert(chains.into_boxed_slice()) {
            return Err(Unreadable("duplicate board chain set"));
        }
    }

    let pos_count = r.count()?;
    let mut positions = Vec::with_capacity(pos_count.min(8));
    for _ in 0..pos_count {
        positions.push(r.small()?);
    }

    let patch_count = r.count()?;
    let mut patch_chains = Vec::with_capacity(patch_count.min(8));
    let mut patch_positions = Vec::with_capacity(patch_count.min(8));
    for _ in 0..patch_count {
        let chain = BoardChainId::from_raw(r.small()?);
        if chain.index() >= chain_lengths.len() {
            return Err(Unreadable("board patch chain"));
        }
        patch_chains.push(chain);
        patch_positions.push(r.small()?);
    }

    let mut ancestry = BoardAncestry {
        events: IndexMap::new(),
        sets,
        positions,
        patch_chains,
        patch_positions,
        chain_lengths,
        placed_frontier: Vec::new(),
    };
    read_and_verify_events(r, &mut ancestry)?;

    let placed_frontier = r.ids()?;
    if placed_frontier != ancestry.expected_frontier() {
        return Err(Unreadable("board frontier"));
    }
    ancestry.placed_frontier = placed_frontier;
    Ok(ancestry)
}

fn read_and_verify_events(
    r: &mut Reader<'_>,
    ancestry: &mut BoardAncestry,
) -> Result<(), Unreadable> {
    let event_count = r.count()?;
    ancestry.events.reserve(event_count.min(8));
    let mut seen_len = vec![0u32; ancestry.chain_lengths.len()];
    let mut scratch = ClockScratch::default();

    for _ in 0..event_count {
        let id = r.id()?;
        if id.millis() > MAX_MILLIS || ancestry.events.contains_key(&id) {
            return Err(Unreadable("board ancestry event id"));
        }
        let replica = if r.flag()? {
            Some(read_replica(r)?)
        } else {
            None
        };
        let deps = r.ids()?;
        if deps.len() > BOARD_MAX_DEPS
            || !strictly_ascending(&deps)
            || deps.iter().any(|dep| !ancestry.events.contains_key(dep))
        {
            return Err(Unreadable("board ancestry deps"));
        }
        let chain = BoardChainId::from_raw(r.small()?);
        let pos = r.small()?;
        let chain_len = ancestry
            .chain_lengths
            .get(chain.index())
            .copied()
            .ok_or(Unreadable("board event chain"))?;
        let expected_pos = seen_len
            .get(chain.index())
            .copied()
            .ok_or(Unreadable("board event chain"))?;
        if pos != expected_pos || pos >= chain_len {
            return Err(Unreadable("board event chain position"));
        }
        let clock_set = BoardSetId::from_raw(r.small()?);
        let clock_start = r.index()?;
        let patch_start = r.index()?;
        let patch_len_u32 = r.small()?;
        let patch_len = u16::try_from(patch_len_u32).map_err(|_| Unreadable("board patch len"))?;
        if usize::from(patch_len) > MAX_PATCH_LEN {
            return Err(Unreadable("board patch len"));
        }

        let spec = ClockSliceSpec {
            chain,
            pos,
            clock_set,
            clock_start,
            patch_start,
            patch_len,
        };
        verify_event_clock(ancestry, &deps, spec, &mut scratch)?;

        let ancestry_digest = read_digest128(r)?;
        let kind = match r.byte()? {
            0 => PlacedKind::Applied,
            1 => PlacedKind::Checkpoint,
            2 => PlacedKind::StandIn,
            3 => PlacedKind::Flaw {
                target: r.optional_id()?,
            },
            _ => return Err(Unreadable("board placed kind")),
        };
        if kind != PlacedKind::StandIn && replica.is_none() {
            return Err(Unreadable("board event replica missing"));
        }

        if let Some(slot) = seen_len.get_mut(chain.index()) {
            *slot = slot.saturating_add(1);
        }
        let boxed_deps = deps.into_boxed_slice();
        if boxed_deps.len() >= 2 {
            record_decode_join(
                ancestry,
                &boxed_deps,
                id,
                (clock_set, clock_start),
                &mut scratch,
            );
        }
        ancestry.events.insert(
            id,
            PlacedEvent {
                replica,
                deps: boxed_deps,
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

    if seen_len != ancestry.chain_lengths {
        return Err(Unreadable("board chain lengths"));
    }
    Ok(())
}

fn record_decode_join(
    ancestry: &BoardAncestry,
    deps: &[EventId],
    id: EventId,
    base_ref: (BoardSetId, usize),
    scratch: &mut ClockScratch,
) {
    let reps = scratch
        .decode_join_cache
        .entry(deps.to_vec().into_boxed_slice())
        .or_default();
    let has_same_base = reps.iter().any(|rep_id| {
        ancestry
            .events
            .get(rep_id)
            .is_some_and(|ev| (ev.clock_set, ev.clock_start) == base_ref)
    });
    if !has_same_base {
        reps.push(id);
    }
}

#[derive(Clone, Copy)]
struct ClockSliceSpec {
    chain: BoardChainId,
    pos: u32,
    clock_set: BoardSetId,
    clock_start: usize,
    patch_start: usize,
    patch_len: u16,
}

fn verify_event_clock(
    ancestry: &BoardAncestry,
    deps: &[EventId],
    spec: ClockSliceSpec,
    scratch: &mut ClockScratch,
) -> Result<(), Unreadable> {
    let base_chains = ancestry
        .sets
        .get_index(spec.clock_set.index())
        .ok_or(Unreadable("board clock set"))?;
    let base_end = spec
        .clock_start
        .checked_add(base_chains.len())
        .ok_or(Unreadable("board clock span"))?;
    let base_positions = ancestry
        .positions
        .get(spec.clock_start..base_end)
        .ok_or(Unreadable("board clock positions"))?;
    let base = BaseView {
        chains: base_chains,
        positions: base_positions,
    };

    let patch_end = spec
        .patch_start
        .checked_add(usize::from(spec.patch_len))
        .ok_or(Unreadable("board patch span"))?;
    let patch_chains = ancestry
        .patch_chains
        .get(spec.patch_start..patch_end)
        .ok_or(Unreadable("board patch chains"))?;
    let patch_positions = ancestry
        .patch_positions
        .get(spec.patch_start..patch_end)
        .ok_or(Unreadable("board patch positions"))?;

    if base.reached(spec.chain).is_some_and(|bp| bp >= spec.pos) {
        return Err(Unreadable("board base own-chain bound"));
    }
    let mut prev_patch_chain: Option<BoardChainId> = None;
    for (&pc, &pp) in patch_chains.iter().zip(patch_positions.iter()) {
        if pc == spec.chain || prev_patch_chain.is_some_and(|prev| prev >= pc) {
            return Err(Unreadable("board patch chain order"));
        }
        if base.reached(pc).is_some_and(|bp| pp <= bp) {
            return Err(Unreadable("board redundant patch entry"));
        }
        prev_patch_chain = Some(pc);
    }

    let patch = PatchSlice {
        chains: patch_chains,
        positions: patch_positions,
    };
    if deps.len() >= 2
        && let Some(reps) = scratch.decode_join_cache.get(deps)
        && let Some(first) = reps.iter().find_map(|rep_id| {
            ancestry
                .events
                .get(rep_id)
                .filter(|ev| ev.clock_set == spec.clock_set && ev.clock_start == spec.clock_start)
        })
    {
        return verify_cached_join_clock(ancestry, first, spec, base, patch, scratch);
    }

    if let Some(anchor_id) = deps.iter().copied().find(|dep_id| {
        ancestry.events.get(dep_id).is_some_and(|dep| {
            dep.clock_set == spec.clock_set && dep.clock_start == spec.clock_start
        })
    }) {
        return verify_layered_clock(ancestry, anchor_id, deps, spec, base, patch, scratch);
    }

    let expected_prev = spec.pos.checked_sub(1);
    ancestry.gather_full_clock(deps, scratch);
    if reached_in_clock(&scratch.clock, spec.chain) != expected_prev {
        return Err(Unreadable("board chain causality"));
    }
    if let Ok(idx) = scratch.clock.binary_search_by_key(&spec.chain, |(c, _)| *c) {
        scratch.clock.remove(idx);
    }
    let decoded_view = ClockView {
        base,
        patch_chains,
        patch_positions,
        own_chain: spec.chain,
    };
    if !decoded_view.entries().eq(scratch.clock.iter().copied()) {
        return Err(Unreadable("board clock mismatch"));
    }
    Ok(())
}

#[derive(Clone, Copy)]
struct PatchSlice<'a> {
    chains: &'a [BoardChainId],
    positions: &'a [u32],
}

fn verify_cached_join_clock(
    ancestry: &BoardAncestry,
    first: &PlacedEvent,
    spec: ClockSliceSpec,
    base: BaseView<'_>,
    patch: PatchSlice<'_>,
    scratch: &mut ClockScratch,
) -> Result<(), Unreadable> {
    scratch.patch.clear();
    let first_view = ancestry.clock_view(first);
    scratch.patch.extend(first_view.patch_entries());
    if let Some(first_prev) = first.pos.checked_sub(1) {
        raise_clock(&mut scratch.patch, first.chain, first_prev);
    }
    check_normalized_patch(base, spec, patch, &mut scratch.patch)
}

fn verify_layered_clock(
    ancestry: &BoardAncestry,
    anchor_id: EventId,
    deps: &[EventId],
    spec: ClockSliceSpec,
    base: BaseView<'_>,
    patch: PatchSlice<'_>,
    scratch: &mut ClockScratch,
) -> Result<(), Unreadable> {
    scratch.patch.clear();
    for &dep_id in deps {
        let Some(dep) = ancestry.events.get(&dep_id) else {
            continue;
        };
        if dep_id != anchor_id && ancestry.reaches(anchor_id, dep_id) {
            continue;
        }
        let view = ancestry.clock_view(dep);
        if dep.clock_set == spec.clock_set && dep.clock_start == spec.clock_start {
            if dep.patch_len > 0 {
                merge_iter(&mut scratch.patch, view.patch_entries(), &mut scratch.spare);
                if scratch.patch.len() > MAX_PATCH_LEN + 1 {
                    return Err(Unreadable("board clock patch mismatch"));
                }
            }
        } else {
            for (c, p) in view.entries() {
                if base.reached(c).is_none_or(|bp| p > bp) {
                    raise_clock(&mut scratch.patch, c, p);
                    if scratch.patch.len() > MAX_PATCH_LEN + 1 {
                        return Err(Unreadable("board clock patch mismatch"));
                    }
                }
            }
        }
        if base.reached(dep.chain).is_none_or(|bp| dep.pos > bp) {
            raise_clock(&mut scratch.patch, dep.chain, dep.pos);
            if scratch.patch.len() > MAX_PATCH_LEN + 1 {
                return Err(Unreadable("board clock patch mismatch"));
            }
        }
    }
    check_normalized_patch(base, spec, patch, &mut scratch.patch)
}

fn check_normalized_patch(
    base: BaseView<'_>,
    spec: ClockSliceSpec,
    patch: PatchSlice<'_>,
    expected: &mut Vec<(BoardChainId, u32)>,
) -> Result<(), Unreadable> {
    normalize_overlay(base, expected);
    if reached_layered(base, expected, spec.chain) != spec.pos.checked_sub(1) {
        return Err(Unreadable("board chain causality"));
    }
    if let Ok(idx) = expected.binary_search_by_key(&spec.chain, |(c, _)| *c) {
        expected.remove(idx);
    }
    let patch_matches = patch.chains.len() == expected.len()
        && patch
            .chains
            .iter()
            .copied()
            .zip(patch.positions.iter().copied())
            .eq(expected.iter().copied());
    if !patch_matches {
        return Err(Unreadable("board clock patch mismatch"));
    }
    Ok(())
}
