use std::collections::BTreeMap;

use super::super::super::ancestry::{BaseView, BoardAncestry, BoardChainId, BoardSetId};
use super::NonVerifiedGraph;
use crate::id::EventId;

pub(super) const TARGET_WORDS: usize = 4;
pub(super) const MAX_BITSET_TARGETS: usize = TARGET_WORDS * 64;
pub(super) const MAX_TARGET_BATCHES: usize = 64;
pub(super) const MAX_TRACKED_INDIRECT_TARGETS: usize = MAX_BITSET_TARGETS * MAX_TARGET_BATCHES;

pub(super) type TargetBits = [u64; TARGET_WORDS];

#[derive(Clone, Copy)]
pub(super) enum TrackedTarget {
    Candidate(EventId),
    Surviving {
        id: EventId,
        chain: BoardChainId,
        pos: u32,
    },
}

fn set_bit(bits: &mut TargetBits, idx: usize) {
    bits[idx / 64] |= 1u64 << (idx % 64);
}

fn has_bit(bits: &TargetBits, idx: usize) -> bool {
    (bits[idx / 64] & (1u64 << (idx % 64))) != 0
}

fn or_bits(dst: &mut TargetBits, src: &TargetBits) {
    for (d, &s) in dst.iter_mut().zip(src.iter()) {
        *d |= s;
    }
}

fn chain_prefix_mask(entries: &[(u32, TargetBits)], max_pos: u32) -> TargetBits {
    let idx = entries.partition_point(|&(pos, _)| pos <= max_pos);
    if idx == 0 {
        [0u64; TARGET_WORDS]
    } else {
        entries[idx - 1].1
    }
}

fn base_clock_mask(
    base: BaseView<'_>,
    surv_prefix_by_chain: &BTreeMap<BoardChainId, Vec<(u32, TargetBits)>>,
) -> TargetBits {
    let mut bits = [0u64; TARGET_WORDS];
    if base.len() <= surv_prefix_by_chain.len() {
        for (chain, seen) in base.entries() {
            if let Some(entries) = surv_prefix_by_chain.get(&chain) {
                let mask = chain_prefix_mask(entries, seen);
                or_bits(&mut bits, &mask);
            }
        }
    } else {
        for (&chain, entries) in surv_prefix_by_chain {
            if let Some(seen) = base.reached(chain) {
                let mask = chain_prefix_mask(entries, seen);
                or_bits(&mut bits, &mask);
            }
        }
    }
    bits
}

fn surviving_node_mask(
    sv: EventId,
    ancestry: &BoardAncestry,
    surv_prefix_by_chain: &BTreeMap<BoardChainId, Vec<(u32, TargetBits)>>,
    base_cache: &mut BTreeMap<(BoardSetId, usize), TargetBits>,
) -> TargetBits {
    let mut bits = [0u64; TARGET_WORDS];
    if surv_prefix_by_chain.is_empty() {
        return bits;
    }
    let Some(sv_node) = ancestry.get(sv) else {
        return bits;
    };
    let view = ancestry.clock_view(sv_node);
    // Deduplicate shared wide base clocks across descendants within the batch (`O(1)` lookup),
    // then overlay only the node's own chain position and bounded patch entries (`<= 16`).
    let base_bits = *base_cache
        .entry((sv_node.clock_set, sv_node.clock_start))
        .or_insert_with(|| base_clock_mask(view.base, surv_prefix_by_chain));
    or_bits(&mut bits, &base_bits);
    if let Some(entries) = surv_prefix_by_chain.get(&sv_node.chain) {
        let mask = chain_prefix_mask(entries, sv_node.pos);
        or_bits(&mut bits, &mask);
    }
    for (chain, seen) in view.patch_entries() {
        if let Some(entries) = surv_prefix_by_chain.get(&chain) {
            let mask = chain_prefix_mask(entries, seen);
            or_bits(&mut bits, &mask);
        }
    }
    bits
}

fn build_surviving_prefix_masks(
    raw: BTreeMap<BoardChainId, Vec<(u32, usize)>>,
) -> BTreeMap<BoardChainId, Vec<(u32, TargetBits)>> {
    let mut out = BTreeMap::new();
    for (chain, mut entries) in raw {
        entries.sort_unstable();
        let mut prefix: Vec<(u32, TargetBits)> = Vec::with_capacity(entries.len());
        let mut acc = [0u64; TARGET_WORDS];
        for (pos, bit) in entries {
            set_bit(&mut acc, bit);
            if let Some(last) = prefix.last_mut()
                && last.0 == pos
            {
                last.1 = acc;
            } else {
                prefix.push((pos, acc));
            }
        }
        out.insert(chain, prefix);
    }
    out
}

pub(super) fn run_bitset_batch(
    chunk: &[TrackedTarget],
    graph: &NonVerifiedGraph,
    ancestry: &BoardAncestry,
    cand_ops: &[[Option<EventId>; 2]],
    cand_nv_idx: &[Option<usize>],
    node_bits: &mut [TargetBits],
    target_reached: &mut [[bool; 2]],
) {
    node_bits.fill([0u64; TARGET_WORDS]);
    let mut bit_of: BTreeMap<EventId, usize> = BTreeMap::new();
    let mut cand_bits: BTreeMap<EventId, usize> = BTreeMap::new();
    let mut surv_raw: BTreeMap<BoardChainId, Vec<(u32, usize)>> = BTreeMap::new();

    for (bit, &target) in chunk.iter().enumerate() {
        match target {
            TrackedTarget::Candidate(id) => {
                bit_of.insert(id, bit);
                cand_bits.insert(id, bit);
            }
            TrackedTarget::Surviving { id, chain, pos } => {
                bit_of.insert(id, bit);
                surv_raw.entry(chain).or_default().push((pos, bit));
            }
        }
    }
    let surv_prefix = build_surviving_prefix_masks(surv_raw);

    if !surv_prefix.is_empty() {
        let mut sv_cache: BTreeMap<EventId, TargetBits> = BTreeMap::new();
        let mut base_cache: BTreeMap<(BoardSetId, usize), TargetBits> = BTreeMap::new();
        for (u, direct) in graph.direct_verified.iter().enumerate() {
            for &sv in direct {
                let mask = *sv_cache.entry(sv).or_insert_with(|| {
                    surviving_node_mask(sv, ancestry, &surv_prefix, &mut base_cache)
                });
                or_bits(&mut node_bits[u], &mask);
            }
        }
    }

    for &u in &graph.topo {
        let mut prop = node_bits[u];
        if let Some(&bit) = cand_bits.get(&graph.node_ids[u]) {
            set_bit(&mut prop, bit);
        }
        for &child in &graph.children[u] {
            or_bits(&mut node_bits[child], &prop);
        }
    }

    for (idx, targets) in cand_ops.iter().enumerate() {
        let Some(u) = cand_nv_idx[idx] else {
            continue;
        };
        for (slot, target_opt) in targets.iter().enumerate() {
            if !target_reached[idx][slot]
                && let Some(target_id) = target_opt
                && let Some(&bit) = bit_of.get(target_id)
                && has_bit(&node_bits[u], bit)
            {
                target_reached[idx][slot] = true;
            }
        }
    }
}
